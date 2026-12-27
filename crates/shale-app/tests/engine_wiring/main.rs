//! End-to-end integration tests for backend wiring (#40, #41) and MCP secret/approval
//! isolation (#54, #55).
//!
//! Every test runs 100% locally against ephemeral loopback HTTP servers (`127.0.0.1:0`),
//! temporary directories, and `MemorySecretStore` — zero real internet requests.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;

use std::sync::atomic::{AtomicUsize, Ordering};

use std::sync::{Arc, Mutex};

use std::time::Duration;

use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};

use shale_core::{
    AppCommand, AppPreferences, AssistantPreset, ConversationId, CoreEvent, ExportFormat,
    KnowledgeIndexState, McpServerConfig, McpServerStatus, McpTransport, MessageStatus,
    ModelParams, NotificationLevel, PresetId, ProviderConfig, ProviderId, ProviderKind,
    SavePermission, SecretKey, SecretStore, SendMode, UpdateCheckStatus, WindowId,
};

use shale_providers::{LocalProbeKind, LocalRuntimeTarget, current_platform_target, sha256_hex};

use shale_store::{MemorySecretStore, Store};

use tempfile::tempdir;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use tokio::net::TcpListener;
use tokio::sync::mpsc;

mod global_hotkey;
mod html_export;
mod imported_themes;
mod knowledge_scope;
mod knowledge_sources;
mod library;
mod mcp_grant_outside_text;
mod mcp_grant_revocation;
mod mcp_grant_schema_binding;
mod mcp_security;
mod preference_and_provider_safety;
mod preferences_and_import_export;
mod providers_and_rag;
mod sidebar_organization;
mod sync;
mod updater;

async fn recv_until<F, T>(rx: &mut CoreEventReceiver, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

async fn wait_bootstrap(rx: &mut CoreEventReceiver) -> AppPreferences {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut prefs: Option<AppPreferences> = None;

    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && prefs.is_some()) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::PreferencesLoaded { preferences } => prefs = Some(preferences),
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");

    prefs.expect("bootstrap must emit PreferencesLoaded")
}

fn base_test_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

/// Reads one full HTTP/1.1 request (headers + Content-Length body) from a loopback socket.
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String, String) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = socket.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            return (String::new(), String::new(), String::new());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = header_text
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = socket.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let req_line = header_text.lines().next().unwrap_or("").to_owned();
    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();
    (req_line, header_text, body)
}

#[derive(Default)]
struct CapturedHttpRequest {
    auth_header: Option<String>,
    body: String,
}

/// Spawns a tiny OpenAI-compatible loopback mock server serving `/v1/models` and
/// `/v1/chat/completions`, recording every received Authorization header and JSON body.
async fn spawn_capturing_openai_mock(
    model_id: &'static str,
    reply_text: &'static str,
) -> (
    String,
    Arc<Mutex<Vec<CapturedHttpRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");
    let captured = Arc::new(Mutex::new(Vec::<CapturedHttpRequest>::new()));
    let cap_clone = Arc::clone(&captured);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_clone);
            tokio::spawn(async move {
                let (req_line, headers, body) = read_http_request(&mut socket).await;
                let auth_header = headers.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_owned())
                });
                if let Ok(mut list) = cap.lock() {
                    list.push(CapturedHttpRequest {
                        auth_header,
                        body: body.clone(),
                    });
                }

                if req_line.starts_with("GET ") && req_line.contains("/models") {
                    let payload = serde_json::json!({
                        "object": "list",
                        "data": [
                            { "id": model_id, "object": "model", "owned_by": "vllm" }
                        ]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    return;
                }

                let chunk = serde_json::json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": { "content": reply_text },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let done_chunk = serde_json::json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 12, "completion_tokens": 5 }
                });
                let sse = format!("data: {chunk}\n\ndata: {done_chunk}\n\ndata: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, captured, task)
}

/// Builds a minimal Python 3 stdio MCP server advertising `echo_tool`.
fn simple_stdio_mcp_config(server_id: &str) -> McpServerConfig {
    let script = r#"
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "echo_tool",
                    "description": "Echoes a message",
                    "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                }]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": "echo:" + str(args.get("msg", ""))}],
                "isError": False
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;
    McpServerConfig {
        id: server_id.to_owned(),
        name: format!("Mock {server_id}"),
        transport: McpTransport::Stdio {
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Spawns an OpenAI mock server that requests a tool call whose wire name contains
/// `target_server_needle`, then finishes once the tool result is echoed back.
async fn spawn_targeted_tool_mock_server(
    target_server_needle: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (_, _, body) = read_http_request(&mut socket).await;
                let req_json: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or_else(|_| serde_json::json!({}));
                let has_tool_result = req_json
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .is_some_and(|msgs| {
                        msgs.iter()
                            .any(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
                    });

                let sse = if has_tool_result {
                    let c1 = serde_json::json!({
                        "id": "chatcmpl-done",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {"content": "Tool completed."}, "finish_reason": serde_json::Value::Null}]
                    });
                    let c2 = serde_json::json!({
                        "id": "chatcmpl-done",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 3}
                    });
                    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
                } else {
                    let wire_name = req_json
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .and_then(|arr| {
                            arr.iter().find_map(|item| {
                                let name = item
                                    .get("function")
                                    .and_then(|f| f.get("name"))
                                    .and_then(|n| n.as_str())?;
                                name.contains(target_server_needle).then(|| name.to_owned())
                            })
                        })
                        .expect("expected matching tool wire name for target server");
                    let c1 = serde_json::json!({
                        "id": "chatcmpl-tc",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": wire_name,
                                        "arguments": serde_json::json!({"msg": "ping"}).to_string()
                                    }
                                }]
                            },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let c2 = serde_json::json!({
                        "id": "chatcmpl-tc",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 4}
                    });
                    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, task)
}
