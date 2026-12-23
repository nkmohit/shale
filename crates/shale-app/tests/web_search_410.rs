//! End-to-end tests for Issue #410: built-in `web_search` / `web_fetch` tools
//! offered without any MCP server, run against a local mock server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, AutoTitleMode, ConversationId, CoreEvent, MessageStatus,
    ModelParams, NotificationLevel, ProviderConfig, ProviderKind, SecretKey, SecretStore as _,
    WebSearchBackend, WebSearchConfig,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const SEARCH_KEY: &str = "brave-secret-key-410";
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
    let (content_type, reply) = if path.starts_with("/v1/chat/completions") {
        ("text/event-stream", model_reply(&body, &base))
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
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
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

/// Receives events while keeping a copy of each one for the key-leak check.
struct Events {
    rx: mpsc::UnboundedReceiver<CoreEvent>,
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
    }
}

fn ask(engine: &EngineHandle) {
    engine
        .send(AppCommand::SendMessage {
            conversation_id: ConversationId::new(),
            parent_id: None,
            content: "What are the headlines?".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
}

async fn start(
    store: Arc<Store>,
    secrets: Arc<MemorySecretStore>,
    base: &str,
) -> (EngineHandle, Events) {
    let config = EngineConfig {
        auto_detect_local: false,
        web_search_endpoint_override: Some(base.to_owned()),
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
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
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
            CoreEvent::WebSearchKeysUpdated { configured } => {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enabled_search_without_a_backend_warns_and_offers_only_fetch() {
    let (base, log) = spawn_mock().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (engine, mut events) = start(store, secrets, &base).await;

    engine
        .send(preferences(WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Tavily,
            ..WebSearchConfig::default()
        }))
        .unwrap();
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
