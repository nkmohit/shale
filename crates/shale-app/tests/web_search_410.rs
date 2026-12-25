//! End-to-end tests for Issue #410: built-in `web_search` / `web_fetch` tools
//! offered without any MCP server, run against a local mock server.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{CoreEventReceiver, EngineConfig, EngineHandle, ShaleEngine};
use shale_core::mcp::scoped_tool_key;
use shale_core::{
    AppCommand, AppPreferences, AutoTitleMode, BUILTIN_WEB_SERVER_ID, ConversationId, CoreEvent,
    KnowledgeFileStatus, MessageId, MessageStatus, ModelParams, NotificationLevel, ProviderConfig,
    ProviderKind, SecretKey, SecretStore as _, WEB_FETCH_TOOL, WEB_SEARCH_TOOL, WebSearchBackend,
    WebSearchConfig,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const SEARCH_KEY: &str = "brave-secret-key-410";
/// The mock rejects this model's requests like an organization without web search.
const SEARCH_DISABLED_MODEL: &str = "claude-sonnet-5-6";
/// The mock answers this model's requests from search results that it does not cite.
const UNCITED_SEARCH_MODEL: &str = "claude-haiku-5-5";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Requests received by the mock as `(path, headers, JSON body)`.
type RequestLog = Arc<Mutex<Vec<(String, String, Value)>>>;

/// Serves both the chat model and the search backend.
///
/// The model calls `web_search`, then `web_fetch` on the mock's own loopback
/// address, then answers. Without tools it answers right away.
async fn spawn_mock() -> (String, RequestLog) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = RequestLog::default();
    let (task_base, task_log) = (base.clone(), Arc::clone(&log));
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve(socket, task_base.clone(), Arc::clone(&task_log)));
        }
    });
    (base, log)
}

async fn serve(mut socket: TcpStream, base: String, log: RequestLog) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        let Ok(n) = socket.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..n]);
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
        if raw.len() >= end + 4 + length {
            break (head, raw[end + 4..].to_vec());
        }
    };
    let path = head.split_whitespace().nth(1).unwrap().to_owned();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut status = "200 OK";
    let (content_type, reply) = if path.starts_with("/v1/chat/completions") {
        ("text/event-stream", model_reply(&body, &base))
    } else if path.starts_with("/v1/messages") {
        if body["model"] == SEARCH_DISABLED_MODEL {
            status = "400 Bad Request";
            let error = json!({ "type": "error", "error": {
                "type": "invalid_request_error",
                "message": "Web search is not enabled for this organization",
            }});
            ("application/json", error.to_string())
        } else {
            ("text/event-stream", claude_reply(&body, &base))
        }
    } else if path.starts_with("/v1/models") {
        let models = json!({ "data": [{
            "id": "no-tools-model",
            "capabilities": { "function_calling": false },
        }]});
        ("application/json", models.to_string())
    } else if path.starts_with("/search") {
        let results = json!({ "web": { "results": [{
            "title": "Example headline",
            "url": "https://example.com/a",
            "description": "Snippet text",
        }]}});
        ("application/json", results.to_string())
    } else {
        ("text/plain", "internal page".to_owned())
    };
    log.lock().unwrap().push((path, head, body));
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
}

fn model_reply(request: &Value, base: &str) -> String {
    let wire_name = |suffix: &str| {
        request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["function"]["name"].as_str())
            .find(|name| name.ends_with(suffix))
            .map(str::to_owned)
    };
    let tool_results = request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .count();
    let call = match tool_results {
        0 => wire_name("web_search").map(|name| (name, json!({ "query": "headlines" }))),
        1 => wire_name("web_fetch").map(|name| (name, json!({ "url": format!("{base}/secret") }))),
        _ => None,
    };
    let (delta, finish) = match call {
        Some((name, arguments)) => (
            json!({ "tool_calls": [{
                "index": 0,
                "id": format!("call_{tool_results}"),
                "type": "function",
                "function": { "name": name, "arguments": arguments.to_string() },
            }]}),
            "tool_calls",
        ),
        None => (json!({ "content": "Done [1]." }), "stop"),
    };
    let first = json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": null }] });
    let last = json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1 },
    });
    format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n")
}

/// Scripts Claude with native web search.
///
/// Round 1 thinks, searches, thinks again, then asks for a second search in
/// parallel with the client tool `web_fetch`, so that search is deferred.
/// Round 2 delivers the deferred result and answers.
fn claude_reply(request: &Value, base: &str) -> String {
    let messages = request["messages"].as_array().unwrap();
    let last = &messages.last().unwrap()["content"][0];
    let question_only = messages.len() == 1;
    let start = |block: Value| (block, Vec::new());
    let search = |id: &str| {
        (
            json!({ "type": "server_tool_use", "id": id, "name": "web_search", "input": {} }),
            vec![json!({ "type": "input_json_delta", "partial_json": "{\"query\":\"news\"}" })],
        )
    };
    let (blocks, stop_reason) = if request["model"] == UNCITED_SEARCH_MODEL {
        let blocks = vec![
            search("srvtoolu_1"),
            start(search_result("srvtoolu_1")),
            start(json!({ "type": "text", "text": "Uncited answer." })),
        ];
        (blocks, "end_turn")
    } else if question_only {
        let fetch = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .find(|name| name.ends_with("web_fetch"))
            .unwrap();
        let blocks = vec![
            start(json!({ "type": "thinking", "thinking": "before", "signature": "sig-before" })),
            search("srvtoolu_1"),
            start(search_result("srvtoolu_1")),
            start(json!({ "type": "thinking", "thinking": "after", "signature": "sig-after" })),
            (
                json!({ "type": "text", "text": "" }),
                vec![
                    json!({ "type": "citations_delta", "citation": citation() }),
                    json!({ "type": "text_delta", "text": "Found one." }),
                ],
            ),
            search("srvtoolu_2"),
            start(json!({
                "type": "tool_use",
                "id": "toolu_1",
                "name": fetch,
                "input": { "url": format!("{base}/secret") },
            })),
        ];
        (blocks, "tool_use")
    } else if last["type"] == "tool_result" {
        let blocks = vec![
            start(search_result("srvtoolu_2")),
            start(json!({ "type": "text", "text": "Final answer." })),
        ];
        (blocks, "end_turn")
    } else {
        (
            vec![start(json!({ "type": "text", "text": "Follow-up." }))],
            "end_turn",
        )
    };
    let mut events = Vec::new();
    for (index, (block, deltas)) in blocks.into_iter().enumerate() {
        events
            .push(json!({ "type": "content_block_start", "index": index, "content_block": block }));
        for delta in deltas {
            events.push(json!({ "type": "content_block_delta", "index": index, "delta": delta }));
        }
        events.push(json!({ "type": "content_block_stop", "index": index }));
    }
    events.push(json!({ "type": "message_delta", "delta": { "stop_reason": stop_reason } }));
    events.push(json!({ "type": "message_stop" }));
    events.iter().map(|ev| format!("data: {ev}\n\n")).collect()
}

fn search_result(id: &str) -> Value {
    json!({ "type": "web_search_tool_result", "tool_use_id": id, "content": [{
        "type": "web_search_result",
        "url": "https://example.com/a",
        "title": "Example headline",
        "encrypted_content": format!("encrypted-{id}"),
    }]})
}

fn citation() -> Value {
    json!({
        "type": "web_search_result_location",
        "url": "https://example.com/a",
        "title": "Example headline",
        "encrypted_index": "encrypted-index",
        "cited_text": "Headline",
    })
}

/// Receives events while keeping a copy of each one for the key-leak check.
struct Events {
    rx: CoreEventReceiver,
    seen: Vec<CoreEvent>,
}

impl Events {
    async fn until<T>(&mut self, mut pick: impl FnMut(&CoreEvent) -> Option<T>) -> T {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let event = self.rx.recv().await.expect("engine stopped");
                let picked = pick(&event);
                self.seen.push(event);
                if let Some(value) = picked {
                    return value;
                }
            }
        })
        .await
        .expect("timed out waiting for event")
    }
}

fn preferences(web_search: WebSearchConfig) -> AppCommand {
    AppCommand::SavePreferences {
        preferences: AppPreferences {
            auto_title_mode: AutoTitleMode::Off,
            web_search,
            ..AppPreferences::default()
        },
        base: None,
    }
}

/// Changes the web search settings and waits until they are stored.
async fn save_preferences(engine: &EngineHandle, events: &mut Events, web_search: WebSearchConfig) {
    engine.send(preferences(web_search.clone())).unwrap();
    events
        .until(|ev| match ev {
            CoreEvent::PreferencesLoaded { preferences } => {
                (preferences.web_search == web_search).then_some(())
            }
            _ => None,
        })
        .await;
}

fn ask(engine: &EngineHandle) {
    ask_model(
        engine,
        ConversationId::new(),
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
    );
}

fn ask_model(
    engine: &EngineHandle,
    conversation_id: ConversationId,
    parent_id: Option<MessageId>,
    provider: ProviderKind,
    model_id: &str,
) {
    engine
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id,
            content: "What are the headlines?".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider,
            model_id: model_id.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
}

async fn start(
    store: Arc<Store>,
    secrets: Arc<MemorySecretStore>,
    base: &str,
) -> (EngineHandle, Events) {
    start_with(store, secrets, base, ProviderKind::OpenAiCompatible).await
}

async fn start_with(
    store: Arc<Store>,
    secrets: Arc<MemorySecretStore>,
    base: &str,
    kind: ProviderKind,
) -> (EngineHandle, Events) {
    let config = EngineConfig {
        auto_detect_local: false,
        web_search_endpoint_override: Some(base.to_owned()),
        force_native_web_search_support: true,
        ..EngineConfig::default()
    };
    let (engine, rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, config);
    let mut events = Events {
        rx,
        seen: Vec::new(),
    };
    events
        .until(|ev| matches!(ev, CoreEvent::WebSearchKeysUpdated { .. }).then_some(()))
        .await;
    let mut provider = ProviderConfig::for_kind(kind);
    provider.base_url = format!("{base}/v1");
    provider.enabled = true;
    engine
        .send(AppCommand::SaveProviderConfig { config: provider })
        .unwrap();
    events
        .until(|ev| match ev {
            CoreEvent::ProvidersUpdated { providers, .. } => providers
                .iter()
                .any(|p| p.base_url.starts_with(base))
                .then_some(()),
            _ => None,
        })
        .await;
    // The engine refuses changed preferences until it has loaded the stored ones.
    let loaded = |ev: &CoreEvent| matches!(ev, CoreEvent::PreferencesLoaded { .. });
    if !events.seen.iter().any(loaded) {
        events.until(|ev| loaded(ev).then_some(())).await;
    }
    (engine, events)
}

fn finished(ev: &CoreEvent) -> Option<MessageStatus> {
    match ev {
        CoreEvent::StreamFinished { status, .. } => Some(status.clone()),
        CoreEvent::StreamError { error, .. } => panic!("stream failed: {error}"),
        _ => None,
    }
}

fn paths(log: &RequestLog) -> Vec<String> {
    log.lock().unwrap().iter().map(|r| r.0.clone()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_tools_follow_the_toggle_approval_gate_ssrf_guard_and_key_hygiene() {
    let (base, log) = spawn_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(dir.path().join("shale.db"), secrets.clone()).unwrap());
    let (engine, mut events) = start(store, secrets.clone(), &base).await;

    // Toggle off (the default): the model is offered no tools.
    engine
        .send(preferences(WebSearchConfig::default()))
        .unwrap();
    ask(&engine);
    events.until(finished).await;
    assert!(log.lock().unwrap()[0].2.get("tools").is_none());

    engine
        .send(AppCommand::SaveWebSearchKey {
            backend: WebSearchBackend::Brave,
            api_key: SecretKey::new(SEARCH_KEY),
        })
        .unwrap();
    events
        .until(|ev| match ev {
            CoreEvent::WebSearchKeysUpdated { configured, .. } => {
                configured.contains(&WebSearchBackend::Brave).then_some(())
            }
            _ => None,
        })
        .await;

    // The message is sent right behind the toggle and must already see it.
    log.lock().unwrap().clear();
    engine
        .send(preferences(WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Brave,
            ..WebSearchConfig::default()
        }))
        .unwrap();
    ask(&engine);

    for expected_tool in ["web_search", "web_fetch"] {
        let (conversation_id, message_id, call) = events
            .until(|ev| match ev {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                } => Some((*conversation_id, *message_id, tool_call.clone())),
                _ => None,
            })
            .await;
        assert_eq!(call.tool_name, expected_tool);
        assert_eq!(
            call.destination.as_deref(),
            (expected_tool == "web_search").then_some("Brave"),
            "the approval card must name the search service"
        );
        if expected_tool == "web_search" {
            assert_eq!(
                paths(&log),
                ["/v1/chat/completions"],
                "nothing may reach the search backend before approval"
            );
        }
        engine
            .send(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id: call.id,
                always_allow: false,
                shown_definition: None,
            })
            .unwrap();
    }
    assert_eq!(events.until(finished).await, MessageStatus::Complete);

    // The SSRF guard refused the loopback fetch: `/secret` was never requested.
    assert_eq!(
        paths(&log),
        [
            "/v1/chat/completions",
            "/search?q=headlines&count=5",
            "/v1/chat/completions",
            "/v1/chat/completions",
        ]
    );
    {
        let log = log.lock().unwrap();
        assert!(log[1].1.contains(SEARCH_KEY), "the backend gets the key");
        let tool_output = |request: &Value| -> String {
            let messages = request["messages"].as_array().unwrap();
            let last_tool = messages.iter().rfind(|m| m["role"] == "tool").unwrap();
            last_tool["content"].as_str().unwrap().to_owned()
        };
        let search_output = tool_output(&log[2].2);
        assert!(
            search_output.contains("[1] https://example.com/a")
                && search_output.contains("Snippet text"),
            "{search_output}"
        );
        let fetch_output = tool_output(&log[3].2);
        assert!(fetch_output.contains("Blocked"), "{fetch_output}");
    }
    let cited = events.seen.iter().any(|ev| {
        matches!(ev, CoreEvent::KnowledgeCitationsLoaded { citations, .. }
            if citations.len() == 1
                && citations[0].url.as_deref() == Some("https://example.com/a")
                && citations[0].relative_path == "Example headline")
    });
    assert!(cited, "search results must surface as citations");

    // The key lives only in the secret store.
    engine.shutdown_and_wait().await;
    for event in &events.seen {
        let dump = format!("{event:?} {}", serde_json::to_string(event).unwrap());
        assert!(!dump.contains(SEARCH_KEY), "key leaked in event: {event:?}");
    }
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            !bytes
                .windows(SEARCH_KEY.len())
                .any(|w| w == SEARCH_KEY.as_bytes()),
            "key leaked into {}",
            path.display()
        );
    }
    let stored = secrets.get("web-search:brave").unwrap().unwrap();
    assert_eq!(stored.expose(), SEARCH_KEY);
}

/// Issue #633: a reply that used both kinds of sources has both after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_and_file_sources_of_a_reply_survive_a_restart() {
    let (base, _log) = spawn_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    std::fs::write(notes.join("news.md"), "headlines of last week\n").unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set("web-search:brave", &SecretKey::new(SEARCH_KEY))
        .unwrap();
    let open = || Arc::new(Store::open(dir.path().join("shale.db"), secrets.clone()).unwrap());
    let store = open();
    let folder = store.add_knowledge_folder("", &notes).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();
    let (engine, mut events) = start(store.clone(), secrets.clone(), &base).await;
    save_preferences(
        &engine,
        &mut events,
        WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Brave,
            ..WebSearchConfig::default()
        },
    )
    .await;
    let chat = ConversationId::new();
    engine
        .send(AppCommand::SendMessage {
            conversation_id: chat,
            parent_id: None,
            content: "What are the headlines?".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let mut reply = None;
    for saved_sources in [1, 2] {
        let (message_id, tool_call_id) = events
            .until(|ev| match ev {
                CoreEvent::ToolApprovalRequested {
                    message_id,
                    tool_call,
                    ..
                } => Some((*message_id, tool_call.id)),
                _ => None,
            })
            .await;
        // Saved while the reply is still being written, so a crash does not lose them.
        assert_eq!(
            store.get_message(message_id).unwrap().citations.len(),
            saved_sources
        );
        reply = Some(message_id);
        engine
            .send(AppCommand::ApproveToolCall {
                conversation_id: chat,
                message_id,
                tool_call_id,
                always_allow: false,
                shown_definition: None,
            })
            .unwrap();
    }
    let reply = reply.unwrap();
    assert_eq!(events.until(finished).await, MessageStatus::Complete);
    engine.shutdown_and_wait().await;
    drop(store);

    let (engine, mut events) = start(open(), secrets.clone(), &base).await;
    engine
        .send(AppCommand::SelectConversation {
            conversation_id: chat,
        })
        .unwrap();
    let sources = events
        .until(|ev| match ev {
            CoreEvent::KnowledgeCitationsLoaded {
                message_id,
                citations,
                ..
            } if *message_id == reply => Some(citations.clone()),
            _ => None,
        })
        .await;
    let shown: Vec<_> = sources
        .iter()
        .map(|c| {
            (
                c.citation_index,
                c.relative_path.as_str(),
                c.url.as_deref(),
                c.file_status,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (1, "news.md", None, KnowledgeFileStatus::Unchanged),
            (
                2,
                "Example headline",
                Some("https://example.com/a"),
                KnowledgeFileStatus::Unknown
            ),
        ]
    );
    engine.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enabled_search_without_a_backend_warns_and_offers_only_fetch() {
    let (base, log) = spawn_mock().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start(store, secrets, &base).await;

    save_preferences(
        &engine,
        &mut events,
        WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Tavily,
            ..WebSearchConfig::default()
        },
    )
    .await;
    ask(&engine);
    events.until(finished).await;

    let warned = events.seen.iter().any(|ev| {
        matches!(ev, CoreEvent::Notification { level: NotificationLevel::Warning, message, .. }
            if message.contains("Tavily"))
    });
    assert!(warned, "the user must learn why search is missing");
    let first_request = log.lock().unwrap()[0].2.clone();
    let tools = first_request["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "shale_web__web_fetch");
    engine.shutdown_and_wait().await;
}

/// Starts an engine on the mock's Anthropic endpoint with web search enabled.
async fn start_claude(base: &str, prefer_native: bool) -> (EngineHandle, Events, Arc<Store>) {
    let kind = ProviderKind::Anthropic;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start_with(store.clone(), secrets, base, kind).await;
    engine
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: kind,
            account: ProviderConfig::for_kind(kind).keychain_account,
            api_key: SecretKey::new("sk-ant-mock"),
        })
        .unwrap();
    events
        .until(|ev| match ev {
            CoreEvent::ProvidersUpdated {
                configured_keys, ..
            } => configured_keys.contains(&kind).then_some(()),
            _ => None,
        })
        .await;
    save_preferences(
        &engine,
        &mut events,
        WebSearchConfig {
            enabled: true,
            prefer_native,
            ..WebSearchConfig::default()
        },
    )
    .await;
    (engine, events, store)
}

/// Web tools have their own switch, so a preset that binds MCP servers neither hides them
/// nor refuses an approved call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_tools_stay_available_with_a_preset_bound_to_mcp_servers() {
    let (base, log) = spawn_mock().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start(store, secrets, &base).await;

    let mut preset = shale_core::builtin_presets().remove(0);
    preset.enabled_mcp_servers = vec!["files".into()];
    let preset_id = preset.id;
    for command in [
        AppCommand::SavePreset { preset },
        AppCommand::SelectPreset { preset_id },
        AppCommand::SaveWebSearchKey {
            backend: WebSearchBackend::Brave,
            api_key: SecretKey::new(SEARCH_KEY),
        },
    ] {
        engine.send(command).unwrap();
    }
    events
        .until(|ev| match ev {
            CoreEvent::WebSearchKeysUpdated { configured, .. } => {
                configured.contains(&WebSearchBackend::Brave).then_some(())
            }
            _ => None,
        })
        .await;
    save_preferences(
        &engine,
        &mut events,
        WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Brave,
            ..WebSearchConfig::default()
        },
    )
    .await;
    ask(&engine);
    for _ in ["web_search", "web_fetch"] {
        let (conversation_id, message_id, tool_call_id) = events
            .until(|ev| match ev {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                } => Some((*conversation_id, *message_id, tool_call.id)),
                _ => None,
            })
            .await;
        engine
            .send(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id,
                always_allow: false,
                shown_definition: None,
            })
            .unwrap();
    }
    assert_eq!(events.until(finished).await, MessageStatus::Complete);
    assert!(
        paths(&log).iter().any(|path| path.starts_with("/search")),
        "the approved search must run"
    );
    engine.shutdown_and_wait().await;
}

fn message_requests(log: &RequestLog) -> Vec<Value> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|r| r.0.starts_with("/v1/messages"))
        .map(|r| r.2.clone())
        .collect()
}

fn block_types(message: &Value) -> Vec<&str> {
    message["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_search_results_and_cap_survive_tool_rounds() {
    let (base, log) = spawn_mock().await;
    let (engine, mut events, store) = start_claude(&base, true).await;
    let chat = ConversationId::new();
    let model = "claude-opus-5-6";
    ask_model(&engine, chat, None, ProviderKind::Anthropic, model);
    let (message_id, tool_call_id) = events
        .until(|ev| match ev {
            CoreEvent::ToolApprovalRequested {
                message_id,
                tool_call,
                ..
            } => Some((*message_id, tool_call.id)),
            _ => None,
        })
        .await;
    engine
        .send(AppCommand::ApproveToolCall {
            conversation_id: chat,
            message_id,
            tool_call_id,
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();
    assert_eq!(events.until(finished).await, MessageStatus::Complete);
    // Later messages do not hold the results, but the reply can quote them.
    let reply = store.get_message(message_id).unwrap();
    assert_eq!(
        reply.outside_origins,
        Some(vec![shale_core::TextOrigin::WebPage])
    );

    // The page that the provider's search cited is saved with the reply.
    engine
        .send(AppCommand::SelectConversation {
            conversation_id: chat,
        })
        .unwrap();
    let saved = events
        .until(|ev| match ev {
            CoreEvent::ConversationLoaded { tree } => {
                Some(tree.get(message_id).unwrap().citations.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].url.as_deref(), Some("https://example.com/a"));

    let requests = message_requests(&log);
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(
        block_types(&messages[1]),
        [
            "thinking",
            "server_tool_use",
            "web_search_tool_result",
            "thinking",
            "text",
            "server_tool_use",
            "tool_use",
        ],
        "the first round must go back complete and in order"
    );
    let blocks = &messages[1]["content"];
    assert_eq!(blocks[1]["input"], json!({ "query": "news" }));
    assert_eq!(blocks[2], search_result("srvtoolu_1"));
    assert_eq!(blocks[4]["citations"], json!([citation()]));
    assert_eq!(blocks[5]["id"], "srvtoolu_2", "the deferred search is kept");
    assert_eq!(
        block_types(&messages[2]),
        ["tool_result"],
        "anything else would end the turn and restart the search limit"
    );
    // Anthropic counts `max_uses` over the replayed turn, so the tool list,
    // including the limit, has to be the same in every round.
    assert_eq!(requests[1]["tools"], requests[0]["tools"]);
    let native = requests[1]["tools"].as_array().unwrap().last().unwrap();
    assert_eq!(native["max_uses"], 5);

    // The next message sends only the answer, without thinking that depended
    // on the search results.
    ask_model(
        &engine,
        chat,
        Some(message_id),
        ProviderKind::Anthropic,
        model,
    );
    assert_eq!(events.until(finished).await, MessageStatus::Complete);
    let requests = message_requests(&log);
    assert_eq!(requests.len(), 3);
    let follow_up = requests[2]["messages"].to_string();
    assert!(follow_up.contains("Final answer."), "{follow_up}");
    assert!(follow_up.contains("sig-before"), "{follow_up}");
    for dropped in ["sig-after", "srvtoolu_", "encrypted-"] {
        assert!(!follow_up.contains(dropped), "{dropped} in {follow_up}");
    }
    engine.shutdown_and_wait().await;
}

/// Later messages hold only the answer, so its mark is all that suspends a grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_from_native_search_is_marked_without_a_citation_or_a_tool_call() {
    let marked = Some(vec![shale_core::TextOrigin::WebPage]);
    let message_id = |ev: &CoreEvent| match ev {
        CoreEvent::StreamFinished { message_id, .. } => Some(*message_id),
        CoreEvent::StreamError { error, .. } => panic!("stream failed: {error}"),
        _ => None,
    };

    let (base, _) = spawn_mock().await;
    let (engine, mut events, store) = start_claude(&base, true).await;
    ask_model(
        &engine,
        ConversationId::new(),
        None,
        ProviderKind::Anthropic,
        UNCITED_SEARCH_MODEL,
    );
    let reply = store.get_message(events.until(message_id).await).unwrap();
    assert_eq!(reply.content, "Uncited answer.");
    assert!(reply.tool_calls.is_empty());
    assert_eq!(reply.outside_origins, marked);
    engine.shutdown_and_wait().await;

    // This client does not report results, so having the search on is enough.
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start(store.clone(), secrets, &base).await;
    for (prefer_native, expected) in [(true, marked), (false, None)] {
        save_preferences(
            &engine,
            &mut events,
            WebSearchConfig {
                enabled: prefer_native,
                prefer_native,
                ..WebSearchConfig::default()
            },
        )
        .await;
        ask(&engine);
        let reply = store.get_message(events.until(message_id).await).unwrap();
        assert!(reply.tool_calls.is_empty());
        assert_eq!(reply.outside_origins, expected);
    }
    engine.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_native_search_names_the_switch_and_is_off_by_default() {
    let (base, log) = spawn_mock().await;
    let (engine, mut events, _) = start_claude(&base, true).await;
    ask_model(
        &engine,
        ConversationId::new(),
        None,
        ProviderKind::Anthropic,
        SEARCH_DISABLED_MODEL,
    );
    let error = events
        .until(|ev| match ev {
            CoreEvent::StreamError { error, .. } => Some(error.clone()),
            _ => None,
        })
        .await;
    assert!(error.contains("Provider search"), "{error}");
    engine.shutdown_and_wait().await;

    // With the default setting, the same model is never offered the billed tool.
    log.lock().unwrap().clear();
    let default = WebSearchConfig::default().prefer_native;
    let (engine, mut events, _) = start_claude(&base, default).await;
    ask_model(
        &engine,
        ConversationId::new(),
        None,
        ProviderKind::Anthropic,
        SEARCH_DISABLED_MODEL,
    );
    events
        .until(|ev| matches!(ev, CoreEvent::StreamError { .. }).then_some(()))
        .await;
    let tools = message_requests(&log)[0]["tools"].to_string();
    assert!(!tools.contains("web_search_20250305"), "{tools}");
    engine.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn models_without_tool_support_get_a_warning_instead_of_web_tools() {
    let (base, log) = spawn_mock().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start(store, secrets, &base).await;
    engine
        .send(AppCommand::RefreshModels {
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
        })
        .unwrap();
    events
        .until(|ev| match ev {
            CoreEvent::ModelsUpdated { models, .. } => models
                .iter()
                .any(|m| m.id == "no-tools-model" && !m.supports_tools)
                .then_some(()),
            _ => None,
        })
        .await;
    save_preferences(
        &engine,
        &mut events,
        WebSearchConfig {
            enabled: true,
            ..WebSearchConfig::default()
        },
    )
    .await;
    ask_model(
        &engine,
        ConversationId::new(),
        None,
        ProviderKind::OpenAiCompatible,
        "no-tools-model",
    );
    events.until(finished).await;
    let warned = events.seen.iter().any(|ev| {
        matches!(ev, CoreEvent::Notification { level: NotificationLevel::Warning, message, .. }
            if message.contains("does not support tools"))
    });
    assert!(warned);
    let offers_tools = log
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.0.starts_with("/v1/chat/completions"))
        .map(|r| r.2.get("tools").is_some());
    assert_eq!(offers_tools, Some(false));
    engine.shutdown_and_wait().await;
}

/// The built-in tools have no server, so the window learns their definition from
/// the tool list only. "Always allow" is refused without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn always_allowed_web_search_runs_without_asking() {
    let (base, log) = spawn_mock().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start(store, secrets, &base).await;
    engine.send(AppCommand::SyncWindowState).unwrap();
    let shown_definition = events
        .until(|ev| match ev {
            CoreEvent::McpServersUpdated { tools, .. } => tools
                .iter()
                .find(|t| t.server_id == BUILTIN_WEB_SERVER_ID && t.name == WEB_SEARCH_TOOL)
                .map(|tool| tool.approval_binding()),
            _ => None,
        })
        .await;
    engine
        .send(AppCommand::SaveWebSearchKey {
            backend: WebSearchBackend::Brave,
            api_key: SecretKey::new(SEARCH_KEY),
        })
        .unwrap();
    events
        .until(|ev| match ev {
            CoreEvent::WebSearchKeysUpdated { configured, .. } => {
                configured.contains(&WebSearchBackend::Brave).then_some(())
            }
            _ => None,
        })
        .await;
    save_preferences(
        &engine,
        &mut events,
        WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Brave,
            ..WebSearchConfig::default()
        },
    )
    .await;
    engine
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: BUILTIN_WEB_SERVER_ID.into(),
            tool_name: WEB_SEARCH_TOOL.into(),
            allowed: true,
            shown_definition: Some(shown_definition),
        })
        .unwrap();
    let grant = scoped_tool_key(BUILTIN_WEB_SERVER_ID, WEB_SEARCH_TOOL);
    events
        .until(|ev| match ev {
            CoreEvent::PreferencesLoaded { preferences } => preferences
                .always_allow_tools
                .contains(&grant)
                .then_some(()),
            _ => None,
        })
        .await;

    ask(&engine);
    // The first question is about the second tool, which has no grant.
    let asked = events
        .until(|ev| match ev {
            CoreEvent::ToolApprovalRequested { tool_call, .. } => Some(tool_call.tool_name.clone()),
            _ => None,
        })
        .await;
    assert_eq!(asked, WEB_FETCH_TOOL);
    assert!(paths(&log).iter().any(|path| path.starts_with("/search")));
    engine.shutdown();
}
