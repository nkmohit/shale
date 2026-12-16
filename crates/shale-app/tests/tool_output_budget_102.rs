//! End-to-end tests for Issue #102:
//! Enforcing per-call and total tool-output budgets on history sent back to the
//! model while preserving full tool outputs in SQLite/UI records.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;
use shale_app::{EngineConfig, ShaleEngine, ToolOutputBudget};
use shale_core::{
    AppCommand, ConversationId, CoreEvent, McpServerConfig, McpServerStatus, McpTransport,
    MessageStatus, ModelParams, ProviderConfig, ProviderKind, SecretKey,
};
use shale_mcp::TOOL_OUTPUT_OMITTED_PREFIX;
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};

async fn recv_until<F, T>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> T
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

async fn wait_bootstrap(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

async fn read_http_json_body(socket: &mut TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.expect("read http headers");
        assert!(n > 0, "unexpected EOF reading HTTP request");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = socket.read(&mut tmp).await.expect("read http body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body_bytes = &buf[header_end..header_end + content_length];
    serde_json::from_slice(body_bytes).expect("valid JSON request body")
}

fn large_output_mcp_config(server_id: &str) -> McpServerConfig {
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
                "serverInfo": {"name": "mock-bulk-fs", "version": "0.1.0"}
            }
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [
                    {
                        "name": "read_file",
                        "description": "Read a file",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"path": {"type": "string"}}
                        }
                    }
                ]
            }
        }
    elif method == "tools/call":
        path = msg.get("params", {}).get("arguments", {}).get("path", "unknown")
        # 2048 copies of 2-byte UTF-8 char 'é' = 4096 UTF-8 bytes plus prefix.
        text = f"{path}:" + ("é" * 2048)
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": text}],
                "isError": False
            }
        }
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    McpServerConfig {
        id: server_id.to_owned(),
        name: "Mock Bulk FS".to_owned(),
        transport: McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec!["-u".to_owned(), "-c".to_owned(), script.to_owned()],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: Some(15),
    }
}

#[tokio::test]
async fn parallel_tool_calls_enforce_model_budget_while_preserving_full_stored_output() {
    let captured_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_requests);
    let req_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&req_counter);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock openai");
    let addr = listener.local_addr().expect("mock openai addr");

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured = Arc::clone(&captured_clone);
            let counter = Arc::clone(&counter_clone);
            tokio::spawn(async move {
                let req_json = read_http_json_body(&mut socket).await;
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                captured.lock().await.push(req_json);

                let sse = if idx == 0 {
                    // Emit 4 parallel read_file tool calls.
                    concat!(
                        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[",
                        "{\"index\":0,\"id\":\"call_0\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}},",
                        "{\"index\":1,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}},",
                        "{\"index\":2,\"id\":\"call_2\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"c.txt\\\"}\"}},",
                        "{\"index\":3,\"id\":\"call_3\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"d.txt\\\"}\"}}",
                        "]},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    concat!(
                        "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Done summarizing.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("in-memory store"));
    let budget = ToolOutputBudget::new(600, 1_100);
    let engine_cfg = EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 4,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
    .with_tool_output_budget(budget);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        engine_cfg,
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = format!("http://{addr}");
    cfg.enabled = true;
    let provider_id = cfg.id;
    let account = cfg.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .expect("save provider");
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAi,
            account,
            api_key: SecretKey::new("sk-test-budget"),
        })
        .expect("set api key");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.kind == ProviderKind::OpenAi) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: large_output_mcp_config("bulk"),
        })
        .expect("save mcp");

    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(c, st)| {
                c.id == "bulk" && matches!(st, McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            content: "Read all four files".to_owned(),
            attachments: vec![],
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send message");

    // Approve all 4 tool calls as they arrive, and wait for stream finish.
    let mut approved_count = 0usize;
    let final_msg_id = recv_until(&mut rx, Duration::from_secs(15), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } => {
            approved_count += 1;
            let _ = handle.send(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id: tool_call.id,
            });
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(approved_count, 4);

    // Full outputs (> 4096 bytes each) must remain intact in SQLite for UI display.
    let stored = store
        .get_message(final_msg_id)
        .expect("load persisted message");
    assert_eq!(stored.tool_calls.len(), 4);
    for tc in &stored.tool_calls {
        let out = tc.output.as_ref().expect("tool call output");
        assert!(
            out.content.len() > 4_096,
            "stored/UI output must remain untruncated, got {} bytes",
            out.content.len()
        );
    }

    // Inspect the second request sent to the provider: tool outputs must obey the budget.
    let reqs = captured_requests.lock().await;
    assert_eq!(reqs.len(), 2, "expected 2 provider rounds");
    let messages = reqs[1]["messages"]
        .as_array()
        .expect("round 2 messages array");
    let tool_msgs: Vec<&str> = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().expect("tool content string"))
        .collect();
    assert_eq!(tool_msgs.len(), 4, "expected 4 tool results sent to model");

    // Call 0 and Call 1 are truncated within per-call & remaining total budget.
    assert!(tool_msgs[0].len() <= budget.per_call_bytes);
    assert!(tool_msgs[0].contains("[truncated:"));
    assert!(tool_msgs[1].len() <= budget.per_call_bytes);
    assert!(tool_msgs[1].contains("[truncated:"));
    assert!(
        tool_msgs[0].len() + tool_msgs[1].len() <= budget.total_bytes,
        "kept bytes {} exceeded total budget {}",
        tool_msgs[0].len() + tool_msgs[1].len(),
        budget.total_bytes
    );

    // Calls 2 and 3 are omitted cleanly with notice once the total budget is exhausted.
    assert!(tool_msgs[2].starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
    assert!(tool_msgs[3].starts_with(TOOL_OUTPUT_OMITTED_PREFIX));

    handle.shutdown();
    server_task.abort();
}
