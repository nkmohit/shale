//! Local models without tool support (#567) and reasoning models in utility calls (#569).

use std::sync::Mutex;

use serde_json::{Value, json};
use shale_core::{
    AppPreferences, AutoTitleMode, Conversation, ConversationId, Message, ToolRefusal,
};
use shale_providers::{LocalProbeKind, LocalRuntimeTarget};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

/// Bodies of all `/v1/chat/completions` requests, in order.
type ChatBodies = Arc<Mutex<Vec<Value>>>;

const PLAIN_MODEL: &str = "gemma3:latest";
const REASONING_MODEL: &str = "deepseek-r1:8b";

fn sse(delta: Value, finish_reason: &str) -> String {
    let content = json!({ "choices": [{ "index": 0, "delta": delta }] });
    let finish =
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }] });
    format!("data: {content}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}

/// Minimal Ollama: `gemma3` cannot use tools and `deepseek-r1` thinks. `show_works` decides
/// whether `/api/show` reports that. `answer` returns the status and body of each chat request.
async fn spawn_mock_ollama(
    show_works: bool,
    answer: impl Fn(&Value) -> (u16, String) + Send + Sync + 'static,
) -> (String, ChatBodies) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock ollama");
    let base_url = format!("http://{}", listener.local_addr().expect("local_addr"));
    let bodies = ChatBodies::default();
    let recorded = Arc::clone(&bodies);
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 8192];
                let (head, body) = loop {
                    let Ok(read @ 1..) = socket.read(&mut chunk).await else {
                        return;
                    };
                    request.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let expected = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, length)| length.trim().parse().unwrap_or(0));
                    if body.len() >= expected {
                        break (head.to_owned(), body.to_owned());
                    }
                };
                let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let (status, content_type, response) = if head.starts_with("GET /api/tags") {
                    let models =
                        json!({ "models": [{ "name": PLAIN_MODEL }, { "name": REASONING_MODEL }] });
                    (200, "application/json", models.to_string())
                } else if head.starts_with("POST /api/show") && show_works {
                    let capabilities = if body["model"] == REASONING_MODEL {
                        json!(["completion", "thinking"])
                    } else {
                        json!(["completion", "vision"])
                    };
                    let shown = json!({ "capabilities": capabilities });
                    (200, "application/json", shown.to_string())
                } else if head.starts_with("POST /v1/chat/completions") {
                    let (status, response) = answer(&body);
                    recorded.lock().unwrap().push(body);
                    (status, "text/event-stream", response)
                } else {
                    (404, "application/json", "{}".to_owned())
                };
                let response = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base_url, bodies)
}

struct TestEngine {
    handle: shale_app::EngineHandle,
    rx: shale_app::CoreEventReceiver,
    store: Arc<Store>,
    /// The latest [`CoreEvent::ToolRefusalsUpdated`] seen by [`Self::send`].
    refused_models: Vec<String>,
    // Holds the crash flag of the mock MCP server.
    tmp: tempfile::TempDir,
}

impl TestEngine {
    async fn spawn(base_url: String) -> Self {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            Arc::clone(&store),
            secrets,
            test_engine_config().with_local_discovery_targets(vec![LocalRuntimeTarget {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: base_url.clone(),
                probe_kind: LocalProbeKind::OllamaTags,
            }]),
        );
        wait_bootstrap(&mut rx).await;
        configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::Ollama).await;
        Self {
            handle,
            rx,
            store,
            refused_models: Vec::new(),
            tmp: tempfile::tempdir().unwrap(),
        }
    }

    async fn connect_mcp_tools(&mut self) {
        let crash_flag = self.tmp.path().join("never-created");
        self.handle
            .send(AppCommand::SaveMcpServer {
                config: mock_stdio_mcp_config("mock", &crash_flag),
            })
            .unwrap();
        recv_until(&mut self.rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::McpServersUpdated { tools, .. }
                if tools
                    .iter()
                    .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    }

    async fn refresh_models(&mut self) -> Vec<shale_core::ModelInfo> {
        self.handle
            .send(AppCommand::RefreshModels {
                provider_id: None,
                provider: ProviderKind::Ollama,
            })
            .unwrap();
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ModelsUpdated {
                provider_id: Some(_),
                provider: ProviderKind::Ollama,
                models,
            } => Some(models),
            _ => None,
        })
        .await
    }

    /// Sends a message and waits for the reply. Returns the warnings shown meanwhile.
    async fn send(&mut self, model_id: &str, params: ModelParams) -> Vec<String> {
        self.handle
            .send(AppCommand::SendMessage {
                conversation_id: ConversationId::new(),
                parent_id: None,
                content: "hi".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::Ollama,
                model_id: model_id.into(),
                params,
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
        let mut warnings = Vec::new();
        let refused_models = &mut self.refused_models;
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished { .. } => Some(()),
            CoreEvent::StreamError { error, .. } => panic!("the turn failed: {error}"),
            CoreEvent::Notification {
                level: NotificationLevel::Warning,
                message,
                ..
            } => {
                warnings.push(message);
                None
            }
            CoreEvent::ToolRefusalsUpdated { refusals } => {
                *refused_models = model_ids(refusals);
                None
            }
            _ => None,
        })
        .await;
        warnings
    }

    /// Waits until the engine reports which models refuse tools.
    async fn next_refused_models(&mut self) -> Vec<String> {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ToolRefusalsUpdated { refusals } => Some(model_ids(refusals)),
            _ => None,
        })
        .await
    }

    /// Stores a finished exchange and returns its conversation.
    fn seed_exchange(&self) -> ConversationId {
        let conversation = Conversation::new("New Chat");
        let id = conversation.id;
        self.store.create_conversation(&conversation).unwrap();
        let user = Message::user(id, None, "Explain how a B-tree handles page splits");
        self.store.insert_message(&user).unwrap();
        let reply = Message::assistant(
            id,
            Some(user.id),
            ProviderKind::Ollama,
            REASONING_MODEL,
            "A full page is divided in two.",
            MessageStatus::Complete,
        );
        self.store.insert_message(&reply).unwrap();
        self.store.set_active_leaf(id, Some(reply.id)).unwrap();
        id
    }

    /// Stores a conversation long enough (> 6 preserved tail messages and > 50% of
    /// Ollama's default 8,192-token window) that budget-targeted compaction runs.
    fn seed_compactable_exchange(&self) -> ConversationId {
        let conversation = Conversation::new("New Chat");
        let id = conversation.id;
        self.store.create_conversation(&conversation).unwrap();
        // Each repetition is 4 estimated tokens; 1,500 repetitions = 6,000 tokens (> 4,096 target).
        let padding = "btree page split analysis ".repeat(1_500);
        let user = Message::user(
            id,
            None,
            format!("Explain how a B-tree handles page splits {padding}"),
        );
        self.store.insert_message(&user).unwrap();
        let reply = Message::assistant(
            id,
            Some(user.id),
            ProviderKind::Ollama,
            REASONING_MODEL,
            "A full page is divided in two.",
            MessageStatus::Complete,
        );
        self.store.insert_message(&reply).unwrap();
        let mut parent = reply.id;
        for i in 0..3 {
            let follow_user = Message::user(id, Some(parent), format!("Follow-up {i}"));
            self.store.insert_message(&follow_user).unwrap();
            let follow_reply = Message::assistant(
                id,
                Some(follow_user.id),
                ProviderKind::Ollama,
                REASONING_MODEL,
                format!("Follow-up reply {i}"),
                MessageStatus::Complete,
            );
            self.store.insert_message(&follow_reply).unwrap();
            parent = follow_reply.id;
        }
        self.store.set_active_leaf(id, Some(parent)).unwrap();
        id
    }

    async fn regenerate_title(&mut self, conversation_id: ConversationId) -> String {
        self.handle
            .send(AppCommand::RegenerateTitle {
                conversation_id,
                provider_id: None,
                provider: ProviderKind::Ollama,
                model_id: REASONING_MODEL.into(),
                local_only: false,
            })
            .unwrap();
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ConversationUpdated { conversation }
                if conversation.id == conversation_id =>
            {
                Some(conversation.title)
            }
            _ => None,
        })
        .await
    }

    /// Compacts the branch. Returns the summary and the notification that reports the result.
    async fn compact(
        &mut self,
        conversation_id: ConversationId,
    ) -> (String, NotificationLevel, String) {
        self.handle
            .send(AppCommand::CompactBranch {
                conversation_id,
                pivot_message_id: None,
                provider_id: None,
                provider: ProviderKind::Ollama,
                model_id: REASONING_MODEL.into(),
                params: ModelParams::default(),
            })
            .unwrap();
        let mut summary_id = None;
        let (level, message) = recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::BranchCompacted {
                summary_message_id, ..
            } => {
                summary_id = Some(summary_message_id);
                None
            }
            CoreEvent::Notification {
                level,
                title,
                message,
            } if title.starts_with("Branch Compacted") => Some((level, message)),
            _ => None,
        })
        .await;
        let summary = self.store.get_message(summary_id.unwrap()).unwrap().content;
        (summary, level, message)
    }
}

fn model_ids(refusals: Vec<ToolRefusal>) -> Vec<String> {
    refusals
        .into_iter()
        .map(|refusal| refusal.model_id)
        .collect()
}

fn offered_tools(bodies: &ChatBodies) -> Vec<bool> {
    let bodies = bodies.lock().unwrap();
    bodies
        .iter()
        .map(|body| body.get("tools").is_some())
        .collect()
}

fn ok_answer(_: &Value) -> (u16, String) {
    (200, sse(json!({ "content": "hello" }), "stop"))
}

/// Answers like Ollama does when a request offers tools to a model that cannot use them.
fn refuse_tools(body: &Value) -> (u16, String) {
    if body.get("tools").is_some() {
        let message = format!("registry.ollama.ai/library/{PLAIN_MODEL} does not support tools");
        return (400, json!({ "error": { "message": message } }).to_string());
    }
    ok_answer(body)
}

#[tokio::test]
async fn tools_are_not_offered_to_models_without_tool_support() {
    let (base_url, bodies) = spawn_mock_ollama(true, refuse_tools).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.connect_mcp_tools().await;
    let models = engine.refresh_models().await;
    assert!(models.iter().all(|model| !model.supports_tools));

    let warnings = engine.send(PLAIN_MODEL, ModelParams::default()).await;

    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        1,
        "the first request must already be accepted"
    );
    assert!(bodies[0].get("tools").is_none());
    // The composer chip explains it, so there is no toast on every turn.
    assert!(warnings.is_empty(), "{warnings:?}");
    engine.handle.shutdown();
}

#[tokio::test]
async fn refused_tools_are_retried_once_and_remembered() {
    let (base_url, bodies) = spawn_mock_ollama(false, refuse_tools).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.connect_mcp_tools().await;
    let models = engine.refresh_models().await;
    assert!(
        models.iter().all(|model| model.supports_tools),
        "without /api/show the model is assumed to accept tools"
    );

    let warnings = engine.send(PLAIN_MODEL, ModelParams::default()).await;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("2 MCP tools were not sent"),
        "{warnings:?}"
    );
    assert!(
        engine
            .send(PLAIN_MODEL, ModelParams::default())
            .await
            .is_empty()
    );

    assert_eq!(offered_tools(&bodies), [true, false, false]);
    engine.handle.shutdown();
}

/// Without a loaded model list nothing but this event tells the UI why tools are missing.
#[tokio::test]
async fn a_refusal_by_an_unlisted_model_is_reported_to_the_ui() {
    let (base_url, bodies) = spawn_mock_ollama(false, refuse_tools).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.connect_mcp_tools().await;

    engine.send(PLAIN_MODEL, ModelParams::default()).await;
    assert_eq!(engine.refused_models, [PLAIN_MODEL]);
    engine.send(PLAIN_MODEL, ModelParams::default()).await;

    assert_eq!(offered_tools(&bodies), [true, false, false]);
    engine.handle.shutdown();
}

#[tokio::test]
async fn discovery_and_a_new_server_forget_a_refusal() {
    let (base_url, bodies) = spawn_mock_ollama(false, refuse_tools).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.connect_mcp_tools().await;
    engine.send(PLAIN_MODEL, ModelParams::default()).await;
    assert_eq!(engine.refused_models, [PLAIN_MODEL]);

    // The model may have been updated, so "Discover local models" lets the server decide again.
    engine
        .handle
        .send(AppCommand::DiscoverLocalRuntimes)
        .unwrap();
    assert!(engine.next_refused_models().await.is_empty());
    engine.send(PLAIN_MODEL, ModelParams::default()).await;
    assert_eq!(offered_tools(&bodies), [true, false, true, false]);
    assert_eq!(engine.refused_models, [PLAIN_MODEL]);

    // Another server says nothing about tools yet, so they are offered to it.
    let (new_url, new_bodies) = spawn_mock_ollama(false, ok_answer).await;
    let mut config = ProviderConfig::for_kind(ProviderKind::Ollama);
    config.base_url = new_url;
    config.enabled = true;
    engine
        .handle
        .send(AppCommand::SaveProviderConfig { config })
        .unwrap();
    assert!(engine.next_refused_models().await.is_empty());
    let warnings = engine.send(PLAIN_MODEL, ModelParams::default()).await;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(offered_tools(&new_bodies), [true]);
    engine.handle.shutdown();
}

/// The listing of the old server said no, which must not count for the new one.
#[tokio::test]
async fn a_new_server_is_not_judged_by_the_old_listing() {
    let (base_url, _) = spawn_mock_ollama(true, refuse_tools).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.connect_mcp_tools().await;
    let models = engine.refresh_models().await;
    assert!(models.iter().all(|model| !model.supports_tools));

    let (new_url, new_bodies) = spawn_mock_ollama(false, ok_answer).await;
    let mut config = ProviderConfig::for_kind(ProviderKind::Ollama);
    config.base_url = new_url;
    config.enabled = true;
    engine
        .handle
        .send(AppCommand::SaveProviderConfig { config })
        .unwrap();
    recv_until(&mut engine.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(_),
            models,
            ..
        } if models.iter().all(|model| model.supports_tools) => Some(()),
        _ => None,
    })
    .await;
    engine.send(PLAIN_MODEL, ModelParams::default()).await;
    assert_eq!(offered_tools(&new_bodies), [true]);
    engine.handle.shutdown();
}

#[tokio::test]
async fn tools_toggle_controls_whether_tools_are_offered() {
    let (base_url, bodies) = spawn_mock_ollama(false, ok_answer).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.connect_mcp_tools().await;

    for tools_enabled in [true, false] {
        let params = ModelParams {
            tools_enabled,
            ..ModelParams::default()
        };
        assert!(engine.send(PLAIN_MODEL, params).await.is_empty());
    }

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies[0]["tools"].as_array().map(Vec::len), Some(2));
    assert!(bodies[1].get("tools").is_none());
    engine.handle.shutdown();
}

/// Thinks through the whole output limit unless thinking is turned off.
fn think_unless_disabled(body: &Value) -> (u16, String) {
    let (delta, finish) = if body["reasoning_effort"] == "none" {
        (json!({ "content": "B-Tree Page Splits" }), "stop")
    } else {
        (json!({ "reasoning": "The user wants" }), "length")
    };
    (200, sse(delta, finish))
}

#[tokio::test]
async fn titles_turn_thinking_off_for_known_reasoning_models() {
    let (base_url, bodies) = spawn_mock_ollama(true, think_unless_disabled).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.refresh_models().await;
    let conversation_id = engine.seed_exchange();

    let title = engine.regenerate_title(conversation_id).await;

    assert_eq!(title, "B-Tree Page Splits");
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["reasoning_effort"], "none");
    assert_eq!(bodies[0]["max_tokens"], 512);
    engine.handle.shutdown();
}

#[tokio::test]
async fn titles_retry_without_thinking_when_only_reasoning_arrives() {
    let (base_url, bodies) = spawn_mock_ollama(true, think_unless_disabled).await;
    let mut engine = TestEngine::spawn(base_url).await;
    // The models are not listed, so nothing says that this one reasons.
    let conversation_id = engine.seed_exchange();

    let title = engine.regenerate_title(conversation_id).await;

    assert_eq!(title, "B-Tree Page Splits");
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("reasoning_effort").is_none());
    assert_eq!(bodies[0]["max_tokens"], 24);
    assert_eq!(bodies[1]["reasoning_effort"], "none");
    assert_eq!(bodies[1]["max_tokens"], 512);
    engine.handle.shutdown();
}

#[tokio::test]
async fn background_auto_title_works_for_reasoning_models() {
    let (base_url, _bodies) = spawn_mock_ollama(true, |body| {
        if body["max_tokens"].is_null() {
            return ok_answer(body);
        }
        think_unless_disabled(body)
    })
    .await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.refresh_models().await;
    engine
        .handle
        .send(AppCommand::SavePreferences {
            preferences: AppPreferences {
                auto_title_mode: AutoTitleMode::ActiveModel,
                ..AppPreferences::default()
            },
            base: None,
        })
        .unwrap();
    engine
        .handle
        .send(AppCommand::SendMessage {
            conversation_id: ConversationId::new(),
            parent_id: None,
            content: "Explain how a B-tree handles page splits".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Ollama,
            model_id: REASONING_MODEL.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    recv_until(&mut engine.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.title == "B-Tree Page Splits" =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    engine.handle.shutdown();
}

#[tokio::test]
async fn compaction_uses_the_model_summary_of_a_reasoning_model() {
    let (base_url, bodies) = spawn_mock_ollama(true, think_unless_disabled).await;
    let mut engine = TestEngine::spawn(base_url).await;
    engine.refresh_models().await;
    let conversation_id = engine.seed_compactable_exchange();

    let (summary, level, _) = engine.compact(conversation_id).await;

    assert_eq!(summary, "B-Tree Page Splits");
    assert_eq!(level, NotificationLevel::Success);
    assert_eq!(bodies.lock().unwrap()[0]["max_tokens"], 4096);
    engine.handle.shutdown();
}

#[tokio::test]
async fn compaction_says_why_it_fell_back_to_the_offline_summary() {
    let only_reasoning = |_: &Value| (200, sse(json!({ "reasoning": "Let me think" }), "stop"));
    let (base_url, bodies) = spawn_mock_ollama(true, only_reasoning).await;
    let mut engine = TestEngine::spawn(base_url).await;
    let conversation_id = engine.seed_compactable_exchange();

    let (summary, level, message) = engine.compact(conversation_id).await;

    assert_eq!(bodies.lock().unwrap().len(), 2, "one retry, not more");
    assert!(summary.contains("Compacted Branch Summary"));
    assert_eq!(level, NotificationLevel::Warning);
    assert!(message.contains("only returned its thinking"), "{message}");
    engine.handle.shutdown();
}
