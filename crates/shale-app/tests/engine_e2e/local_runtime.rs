//! Context size, residency and truncation warnings against a mock Ollama server.

use std::sync::Mutex;

use serde_json::{Value, json};
use shale_core::{AppPreferences, ConversationId, KeepLoaded, OllamaSettings, ProviderId};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

const MODEL: &str = "llama3.2:latest";

type Requests = Arc<Mutex<Vec<(String, Value)>>>;

/// A server with one model that supports 131,072 tokens. It reads at most `num_ctx`
/// tokens of a prompt, and reports the model as loaded between a chat and its unload.
async fn spawn_mock_ollama(prompt_tokens: u64) -> (String, Requests) {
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
                let loaded = recorded
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find_map(|(path, _): &(String, Value)| match path.as_str() {
                        "/api/chat" => Some(true),
                        "/api/generate" => Some(false),
                        _ => None,
                    })
                    .unwrap_or(false);
                let answer = match path.as_str() {
                    "/api/tags" => json!({ "models": [{ "name": MODEL }] }),
                    "/api/ps" if loaded => json!({ "models": [{ "model": MODEL }] }),
                    "/api/ps" => json!({ "models": [] }),
                    "/api/show" => json!({ "model_info": {
                        "general.architecture": "llama", "llama.context_length": 131_072,
                    } }),
                    "/api/chat" => json!({
                        "message": { "role": "assistant", "content": "A fine answer" },
                        "done": true, "done_reason": "stop", "eval_count": 3,
                        "prompt_eval_count": prompt_tokens
                            .min(body["options"]["num_ctx"].as_u64().unwrap_or(4_096)),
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

struct Chat {
    handle: shale_app::EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
    card: ProviderId,
    conversation: ConversationId,
}

impl Chat {
    /// Starts an engine with one Ollama card and an empty chat.
    async fn start(base_url: String) -> Self {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets,
            test_engine_config(),
        );
        wait_bootstrap(&mut rx).await;
        let mut config = ProviderConfig::for_kind(ProviderKind::Ollama);
        config.display_name = "Mock Ollama".into();
        config.base_url = base_url;
        let card = config.id;
        handle
            .send(AppCommand::SaveProviderConfig { config })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ProvidersUpdated { providers, .. } => {
                providers.iter().any(|p| p.id == card).then_some(())
            }
            _ => None,
        })
        .await;
        handle
            .send(AppCommand::CreateConversation {
                title: None,
                folder_id: None,
                preset_id: None,
            })
            .unwrap();
        let conversation = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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

    fn save(&self, settings: OllamaSettings) {
        let preferences = AppPreferences {
            ollama: [(self.card, settings)].into(),
            ..AppPreferences::default()
        };
        self.handle
            .send(AppCommand::SavePreferences { preferences })
            .unwrap();
    }

    fn send(&self, content: String) {
        self.handle
            .send(AppCommand::SendMessage {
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

#[tokio::test]
async fn gauge_and_request_use_the_same_context_size_and_the_model_is_unloaded_last() {
    let (base_url, requests) = spawn_mock_ollama(20).await;
    let mut chat = Chat::start(base_url).await;
    chat.handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(chat.card),
            provider: ProviderKind::Ollama,
        })
        .unwrap();
    // The model supports 131,072 tokens, but that much memory is not taken unasked.
    assert_eq!(chat.next_window().await, 8_192);
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _)| !matches!(path.as_str(), "/api/chat" | "/api/generate")),
        "listing models must not load one"
    );

    chat.save(OllamaSettings {
        context_tokens: Some(262_144),
        keep_loaded: KeepLoaded::UnloadAfterReply,
    });
    let window = chat.next_window().await;
    assert_eq!(window, 131_072, "the choice, up to the limit of the model");

    chat.send("Please explain how the borrow checker works".into());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !requests
            .lock()
            .unwrap()
            .iter()
            .any(|(path, _)| path == "/api/generate")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the model must be unloaded after the reply");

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
async fn a_prompt_that_the_server_cut_is_reported() {
    let (base_url, _requests) = spawn_mock_ollama(6_000).await;
    let mut chat = Chat::start(base_url).await;
    chat.save(OllamaSettings {
        context_tokens: Some(4_096),
        ..OllamaSettings::default()
    });
    recv_until(&mut chat.rx, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::PreferencesLoaded { .. }).then_some(())
    })
    .await;
    chat.send("word ".repeat(6_000));
    let message = recv_until(&mut chat.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification { title, message, .. }
            if title == "Context Truncated by the Server" =>
        {
            Some(message)
        }
        _ => None,
    })
    .await;
    assert!(
        message.contains("read about 4096") && message.contains("Raise Context size"),
        "unexpected warning: {message}"
    );
}
