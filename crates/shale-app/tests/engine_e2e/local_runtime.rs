//! Context size, residency and truncation warnings against a mock Ollama server.

use std::sync::Mutex;

use serde_json::{Value, json};
use shale_core::{AppPreferences, ConversationId, KeepLoaded, OllamaSettings, ProviderId};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

const MODEL: &str = "llama3.2:latest";

type Requests = Arc<Mutex<Vec<(String, Value)>>>;

/// Context size that the mock server chooses when a request names none.
const SERVER_SIZE: u64 = 32_768;

/// How the mock server differs from an up-to-date Ollama that nobody else uses.
#[derive(Clone, Copy, Default)]
struct Mock {
    /// Tokens of each prompt. The server reads as many as fit.
    prompt_tokens: u64,
    /// Another program had the model loaded before the test.
    loaded_elsewhere: bool,
    /// A version that shortens long prompts without an error.
    old_version: bool,
}

/// A server with one model that supports 131,072 tokens. It lists the model as loaded
/// between a chat and its unload.
async fn spawn_mock_ollama(mock: Mock) -> (String, Requests) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock ollama");
    let base_url = format!("http://{}", listener.local_addr().expect("local_addr"));
    let requests: Requests = Arc::default();
    let recorded = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let (path, body) = loop {
                    match socket.read(&mut chunk).await {
                        Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                    if let Some(request) = parse_request(&raw) {
                        break request;
                    }
                };
                let size_of =
                    |body: &Value| body["options"]["num_ctx"].as_u64().unwrap_or(SERVER_SIZE);
                let loaded = recorded
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find_map(|(path, body): &(String, Value)| match path.as_str() {
                        "/api/chat" => Some(Some(size_of(body))),
                        "/api/generate" => Some(None),
                        _ => None,
                    })
                    .unwrap_or_else(|| mock.loaded_elsewhere.then_some(SERVER_SIZE));
                let answer = match path.as_str() {
                    "/api/tags" => json!({ "models": [{ "name": MODEL }] }),
                    "/api/version" if mock.old_version => json!({ "version": "0.12.5" }),
                    "/api/version" => json!({ "version": "0.40.25" }),
                    "/api/ps" => match loaded {
                        Some(size) => json!({ "models": [
                            { "model": MODEL, "context_length": size },
                        ] }),
                        None => json!({ "models": [] }),
                    },
                    "/api/show" => json!({ "model_info": {
                        "general.architecture": "llama", "llama.context_length": 131_072,
                    } }),
                    "/api/chat" => json!({
                        "message": { "role": "assistant", "content": "A fine answer" },
                        "done": true, "done_reason": "stop", "eval_count": 3,
                        "prompt_eval_count": mock.prompt_tokens.min(size_of(&body)),
                    }),
                    _ => json!({ "done": true, "done_reason": "unload" }),
                }
                .to_string();
                recorded.lock().unwrap().push((path, body));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base_url, requests)
}

/// Bodies of the requests to `path` so far.
fn bodies(requests: &Requests, path: &str) -> Vec<Value> {
    let requests = requests.lock().unwrap();
    requests
        .iter()
        .filter(|(requested, _)| requested == path)
        .map(|(_, body)| body.clone())
        .collect()
}

/// Path and JSON body, once the whole request has arrived.
fn parse_request(raw: &[u8]) -> Option<(String, Value)> {
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| value.trim().parse().unwrap_or(0));
    let body = raw.get(head_end..head_end + length)?;
    let path = head.split_whitespace().nth(1)?.to_owned();
    Some((path, serde_json::from_slice(body).unwrap_or(Value::Null)))
}

/// Saves an Ollama card and waits until the engine knows it.
async fn add_card(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    name: &str,
    base_url: String,
) -> ProviderId {
    let mut config = ProviderConfig::for_kind(ProviderKind::Ollama);
    config.display_name = name.into();
    config.base_url = base_url;
    let card = config.id;
    handle
        .send(AppCommand::SaveProviderConfig { config })
        .unwrap();
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => {
            providers.iter().any(|p| p.id == card).then_some(())
        }
        _ => None,
    })
    .await;
    card
}

struct Chat {
    handle: shale_app::EngineHandle,
    rx: CoreEventReceiver,
    card: ProviderId,
    conversation: ConversationId,
}

impl Chat {
    /// Starts an engine with one Ollama card and an empty chat.
    async fn start(base_url: String) -> Self {
        Self::start_with(base_url, test_engine_config()).await
    }

    async fn start_with(base_url: String, engine_config: shale_app::EngineConfig) -> Self {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets,
            engine_config,
        );
        wait_bootstrap(&mut rx).await;
        let card = add_card(&handle, &mut rx, "Mock Ollama", base_url).await;
        handle
            .send(AppCommand::CreateConversation {
                title: None,
                folder_id: None,
                preset_id: None,
                request_id: None,
            })
            .unwrap();
        let conversation = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
            _ => None,
        })
        .await;
        Self {
            handle,
            rx,
            card,
            conversation,
        }
    }

    /// The window of the model in the next list for the card, as the gauge shows it.
    async fn next_window(&mut self) -> u32 {
        let card = self.card;
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ModelsUpdated {
                provider_id: Some(id),
                models,
                ..
            } if id == card => models
                .iter()
                .find(|m| m.id == MODEL)
                .map(|m| m.context_window),
            _ => None,
        })
        .await
    }

    /// Saves the settings of the card and waits until they apply.
    async fn save(&mut self, settings: OllamaSettings) {
        let preferences = AppPreferences {
            ollama: [(self.card, settings)].into(),
            ..AppPreferences::default()
        };
        self.handle
            .send(AppCommand::SavePreferences {
                preferences,
                base: None,
            })
            .unwrap();
        recv_until(&mut self.rx, Duration::from_secs(3), |ev| {
            matches!(ev, CoreEvent::PreferencesLoaded { .. }).then_some(())
        })
        .await;
    }

    /// Message of the next notification with this title.
    async fn notification(&mut self, wanted: &str) -> String {
        recv_until(&mut self.rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == wanted => Some(message),
            _ => None,
        })
        .await
    }

    /// Sends `content`, waits for the reply, compacts the branch and returns the text of
    /// the summary with the titles and messages of all notifications up to the last one.
    async fn send_and_compact(&mut self, content: String) -> (String, Vec<(String, String)>) {
        self.send(content);
        recv_until(&mut self.rx, Duration::from_secs(10), |ev| {
            matches!(ev, CoreEvent::StreamFinished { .. }).then_some(())
        })
        .await;
        // Keep the initial long turn outside the 6 preserved tail messages.
        for i in 0..3 {
            self.send(format!("short follow-up {i}"));
            recv_until(&mut self.rx, Duration::from_secs(10), |ev| {
                matches!(ev, CoreEvent::StreamFinished { .. }).then_some(())
            })
            .await;
        }
        self.handle
            .send(AppCommand::CompactBranch {
                conversation_id: self.conversation,
                pivot_message_id: None,
                provider_id: Some(self.card),
                provider: ProviderKind::Ollama,
                model_id: MODEL.into(),
                params: ModelParams::default(),
            })
            .unwrap();
        let mut summary = String::new();
        let mut notices = Vec::new();
        recv_until(&mut self.rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::MessageAdded { message, .. } if summary.is_empty() => {
                summary = message.content.clone();
                None
            }
            CoreEvent::Notification { title, message, .. } => {
                let is_last = title.starts_with("Branch Compacted");
                notices.push((title, message));
                is_last.then_some(())
            }
            _ => None,
        })
        .await;
        (summary, notices)
    }

    fn send(&self, content: String) {
        self.handle
            .send(AppCommand::SendMessage {
                preset_id: shale_core::ActivePreset::None,
                conversation_id: self.conversation,
                parent_id: None,
                content,
                attachments: Vec::new(),
                provider_id: Some(self.card),
                provider: ProviderKind::Ollama,
                model_id: MODEL.into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
    }
}

async fn wait_for_unload(requests: &Requests) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while bodies(requests, "/api/generate").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the model must be unloaded after the reply");
}

#[tokio::test]
async fn the_server_chooses_the_size_and_the_gauge_follows_after_the_reply() {
    let (base_url, requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 20,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(chat.card),
            provider: ProviderKind::Ollama,
        })
        .unwrap();
    // Nothing is known about the size yet, and the maximum is not what the server uses.
    assert_eq!(chat.next_window().await, 8_192);
    assert!(
        bodies(&requests, "/api/chat").is_empty() && bodies(&requests, "/api/generate").is_empty(),
        "listing models must not load one"
    );

    chat.send("hi".into());
    assert_eq!(u64::from(chat.next_window().await), SERVER_SIZE);
    let sent = bodies(&requests, "/api/chat");
    assert_eq!(sent[0]["options"].get("num_ctx"), None);
    assert_eq!(sent[0]["truncate"], false);
}

#[tokio::test]
async fn a_card_without_a_list_gets_one_with_the_size_in_use() {
    let (base_url, _requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 20,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.send("hi".into());
    assert_eq!(u64::from(chat.next_window().await), SERVER_SIZE);
}

#[tokio::test]
async fn a_chosen_size_is_used_everywhere_and_the_model_is_unloaded_last() {
    let (base_url, requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 20,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(chat.card),
            provider: ProviderKind::Ollama,
        })
        .unwrap();
    chat.next_window().await;
    let preferences = AppPreferences {
        ollama: [(
            chat.card,
            OllamaSettings {
                context_tokens: Some(262_144),
                keep_loaded: KeepLoaded::UnloadAfterReply,
            },
        )]
        .into(),
        ..AppPreferences::default()
    };
    chat.handle
        .send(AppCommand::SavePreferences {
            preferences,
            base: None,
        })
        .unwrap();
    let window = chat.next_window().await;
    assert_eq!(window, 131_072, "the choice, up to the limit of the model");

    chat.send("Please explain how the borrow checker works".into());
    wait_for_unload(&requests).await;

    let requests = requests.lock().unwrap();
    let loading: Vec<_> = requests
        .iter()
        .filter(|(path, _)| matches!(path.as_str(), "/api/chat" | "/api/generate"))
        .collect();
    // The reply and the automatic title use the same size, so nothing is reloaded.
    for (path, body) in &loading[..2] {
        assert_eq!(path, "/api/chat");
        assert_eq!(body["options"]["num_ctx"], window);
    }
    assert_eq!(
        loading[2].1,
        json!({ "model": MODEL, "keep_alive": 0, "stream": false })
    );
}

#[tokio::test]
async fn a_model_that_another_program_loaded_stays_loaded() {
    let (base_url, requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 20,
        loaded_elsewhere: true,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.save(OllamaSettings {
        keep_loaded: KeepLoaded::UnloadAfterReply,
        ..OllamaSettings::default()
    })
    .await;
    chat.send("hi".into());
    let message = chat.notification("Model Left Loaded").await;
    assert!(message.contains(MODEL), "unexpected notice: {message}");
    // The size in use is read after the reply, when an unload would be on its way.
    chat.next_window().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(bodies(&requests, "/api/generate"), Vec::<Value>::new());
}

#[tokio::test]
async fn a_prompt_that_an_old_server_cut_is_reported() {
    let (base_url, _requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 6_000,
        old_version: true,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.save(OllamaSettings {
        context_tokens: Some(4_096),
        ..OllamaSettings::default()
    })
    .await;
    chat.send("word ".repeat(6_000));
    let message = chat.notification("Context Truncated by the Server").await;
    assert!(
        message.contains("read about 4096") && message.contains("Raise Context size"),
        "unexpected warning: {message}"
    );
}

#[tokio::test]
async fn a_summary_of_chinese_text_is_kept_when_only_the_estimate_is_too_high() {
    // The estimate (~10,000 tokens) fits inside the configured 16,384 window, so compaction sends
    // one request; the server reports 5,500 real tokens (below the 60% warning threshold of the
    // estimate, yet above `sent_at_least` ~5,000), so the summary is kept with a warning.
    let (base_url, _requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 5_500,
        old_version: true,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.save(OllamaSettings {
        context_tokens: Some(16_384),
        ..OllamaSettings::default()
    })
    .await;
    let (summary, notices) = chat.send_and_compact("文".repeat(10_000)).await;
    assert_eq!(summary, "A fine answer");
    let titles: Vec<&str> = notices.iter().map(|(title, _)| title.as_str()).collect();
    assert!(titles.contains(&"Summary May Be Incomplete"), "{titles:?}");
    let (_, last) = notices.last().unwrap();
    assert!(!last.contains("outline"), "unexpected note: {last}");
}

#[tokio::test]
async fn a_summary_of_a_cut_chat_is_replaced_by_the_outline() {
    // Simulate an old server that silently drops most of a chunked prompt even after proactive
    // chunking sized each request to the configured 4,096 context.
    let (base_url, _requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 500,
        old_version: true,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.save(OllamaSettings {
        context_tokens: Some(4_096),
        ..OllamaSettings::default()
    })
    .await;
    let (summary, notices) = chat.send_and_compact("word ".repeat(6_000)).await;
    assert_ne!(summary, "A fine answer");
    let (_, last) = notices.last().unwrap();
    assert!(
        last.contains("read only part of the chat") && last.contains("outline"),
        "unexpected note: {last}"
    );
}

#[tokio::test]
async fn a_low_count_from_a_server_that_refuses_long_prompts_is_no_warning() {
    // Chinese text needs far fewer tokens than the estimate.
    let (base_url, _requests) = spawn_mock_ollama(Mock {
        prompt_tokens: 2_000,
        ..Mock::default()
    })
    .await;
    let mut chat = Chat::start(base_url).await;
    chat.send("文".repeat(6_000));
    let warned = recv_until(&mut chat.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Context Truncated by the Server" => {
            Some(true)
        }
        // The warning would come before the end of the reply.
        CoreEvent::StreamFinished { .. } => Some(false),
        _ => None,
    })
    .await;
    assert!(!warned);
}

#[tokio::test]
async fn scanned_sizes_go_only_to_the_card_of_that_server() {
    let mock = Mock {
        prompt_tokens: 20,
        ..Mock::default()
    };
    let (scanned_url, _) = spawn_mock_ollama(mock).await;
    let (other_url, other_requests) = spawn_mock_ollama(mock).await;
    let config = test_engine_config().with_local_discovery_targets(vec![
        shale_providers::LocalRuntimeTarget {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: scanned_url.clone(),
            probe_kind: shale_providers::LocalProbeKind::OllamaTags,
        },
    ]);
    let mut chat = Chat::start_with(scanned_url, config).await;
    let scanned_card = chat.card;
    // Added last, so it is the default card for Ollama.
    chat.card = add_card(&chat.handle, &mut chat.rx, "Other Computer", other_url).await;
    chat.save(OllamaSettings {
        context_tokens: Some(262_144),
        ..OllamaSettings::default()
    })
    .await;
    chat.handle.send(AppCommand::DiscoverLocalRuntimes).unwrap();
    let card = recv_until(&mut chat.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(id),
            provider: ProviderKind::Ollama,
            ..
        } => Some(id),
        _ => None,
    })
    .await;
    assert_eq!(card, scanned_card);

    // Nobody asked the other computer about its model, so the choice is not limited.
    chat.send("hi".into());
    recv_until(&mut chat.rx, Duration::from_secs(10), |ev| {
        matches!(ev, CoreEvent::StreamFinished { .. }).then_some(())
    })
    .await;
    let sent = bodies(&other_requests, "/api/chat");
    assert_eq!(sent[0]["options"]["num_ctx"], 262_144);
}
