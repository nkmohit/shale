//! End-to-end tests for Issue #102:
//! Enforcing per-call and total tool-output budgets on history sent back to the
//! model while preserving full tool outputs in SQLite/UI records.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine, ToolOutputBudget};
use shale_core::{
    AppCommand, ConversationId, CoreEvent, McpServerConfig, McpServerStatus, McpTransport,
    MessageStatus, ModelParams, ProviderConfig, ProviderKind, SecretKey, TokenMeasurement,
};
use shale_mcp::TOOL_OUTPUT_OMITTED_PREFIX;
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// The budgeted output in a tool message, without the frame that marks it as outside
/// text. The frame does not count toward the budget.
fn unframed(tool_message: &Value) -> &str {
    let content = tool_message["content"].as_str().expect("tool content");
    let (frame, body) = content.split_once("\n\n").expect("frame");
    assert!(frame.starts_with("<untrusted_text source=\"tool_result\""));
    body.strip_suffix("\n</untrusted_text>")
        .expect("frame is closed")
}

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

async fn wait_bootstrap(rx: &mut CoreEventReceiver) {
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
                        "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":2000,\"completion_tokens\":5,\"total_tokens\":2005}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    concat!(
                        "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Done summarizing.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"id\":\"c2\",\"choices\":[],\"usage\":{\"prompt_tokens\":2000,\"completion_tokens\":5,\"total_tokens\":2005}}\n\n",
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
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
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
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");

    // Approve all 4 tool calls as they arrive, and wait for stream finish.
    let mut approved_count = 0usize;
    let mut estimates = Vec::new();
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
                always_allow: false,
                shown_definition: None,
            });
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::TokensMeasured(TokenMeasurement::Request {
            estimated_tokens,
            reported_input_tokens,
            ..
        }) => {
            assert_eq!(reported_input_tokens, 2_000);
            estimates.push(estimated_tokens);
            None
        }
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(approved_count, 4);

    // Each round is compared with its own usage (#607). The second estimate must describe the
    // shortened outputs that were sent, not the 4 x 1,000 tokens that are stored.
    assert_eq!(estimates.len(), 2, "one measurement per round");
    assert!(estimates[1] > estimates[0]);
    assert!(estimates[1] - estimates[0] < 1_500, "{estimates:?}");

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
        .map(unframed)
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

#[tokio::test]
async fn multi_round_and_multi_turn_preserve_newest_tool_outputs_over_older_turns() {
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

                let sse = match idx {
                    0 => concat!(
                        // Turn 1, Round 0: 2 large calls that saturate the total budget (1100 B).
                        "data: {\"id\":\"t1r0\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[",
                        "{\"index\":0,\"id\":\"t1_r0_c0\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"turn1_r0_a.txt\\\"}\"}},",
                        "{\"index\":1,\"id\":\"t1_r0_c1\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"turn1_r0_b.txt\\\"}\"}}",
                        "]},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"t1r0\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    1 => concat!(
                        // Turn 1, Round 1: 2 fresh large calls in the next round.
                        "data: {\"id\":\"t1r1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[",
                        "{\"index\":0,\"id\":\"t1_r1_c0\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"turn1_r1_a.txt\\\"}\"}},",
                        "{\"index\":1,\"id\":\"t1_r1_c1\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"turn1_r1_b.txt\\\"}\"}}",
                        "]},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"t1r1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    2 => concat!(
                        // Turn 1, Round 2: final response for Turn 1.
                        "data: {\"id\":\"t1r2\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Turn 1 done.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"t1r2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    3 => concat!(
                        // Turn 2, Round 0: fresh tool call after Turn 1 already exceeded total_bytes.
                        "data: {\"id\":\"t2r0\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[",
                        "{\"index\":0,\"id\":\"t2_r0_c0\",\"type\":\"function\",\"function\":{\"name\":\"bulk__read_file\",\"arguments\":\"{\\\"path\\\":\\\"turn2_r0_a.txt\\\"}\"}}",
                        "]},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"t2r0\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    _ => concat!(
                        // Turn 2, Round 1: final response for Turn 2.
                        "data: {\"id\":\"t2r1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Turn 2 done.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"t2r1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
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
        max_tool_rounds: 6,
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
            api_key: SecretKey::new("sk-test-budget-multi"),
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
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Turn 1: triggers Round 0 (2 calls) + Round 1 (2 calls) + Round 2 (final text).
    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            content: "First turn".to_owned(),
            attachments: vec![],
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn 1");

    let turn1_msg_id = recv_until(&mut rx, Duration::from_secs(15), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } => {
            let _ = handle.send(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id: tool_call.id,
                always_allow: false,
                shown_definition: None,
            });
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("turn 1 stream error: {error}"),
        _ => None,
    })
    .await;

    // Turn 2: follow-up user message in the same conversation whose history already has Turn 1's 4 large outputs.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(turn1_msg_id),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            content: "Second turn".to_owned(),
            attachments: vec![],
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn 2");

    let turn2_msg_id = recv_until(&mut rx, Duration::from_secs(15), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } => {
            let _ = handle.send(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id: tool_call.id,
                always_allow: false,
                shown_definition: None,
            });
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("turn 2 stream error: {error}"),
        _ => None,
    })
    .await;

    // Both persisted assistant messages retain full untruncated outputs in SQLite.
    let stored_t1 = store.get_message(turn1_msg_id).expect("load turn 1 msg");
    assert_eq!(stored_t1.tool_calls.len(), 4);
    for tc in &stored_t1.tool_calls {
        assert!(tc.output.as_ref().expect("output").content.len() > 4_096);
    }
    let stored_t2 = store.get_message(turn2_msg_id).expect("load turn 2 msg");
    assert_eq!(stored_t2.tool_calls.len(), 1);
    assert!(
        stored_t2.tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content
            .len()
            > 4_096
    );

    let reqs = captured_requests.lock().await;
    assert_eq!(
        reqs.len(),
        5,
        "expected 3 rounds in turn 1 + 2 rounds in turn 2"
    );

    // Request 2 (Turn 1, Round 2): Round 1's fresh tool outputs must be preserved (truncated, not omitted),
    // while Round 0's older outputs are omitted.
    let r2_tools: Vec<&str> = reqs[2]["messages"]
        .as_array()
        .expect("req 2 messages")
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(unframed)
        .collect();
    assert_eq!(r2_tools.len(), 4);
    assert!(r2_tools[0].starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
    assert!(r2_tools[1].starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
    assert!(r2_tools[2].starts_with("turn1_r1_a.txt:"));
    assert!(r2_tools[2].len() <= budget.per_call_bytes);
    assert!(r2_tools[3].starts_with("turn1_r1_b.txt:"));
    assert!(r2_tools[3].len() <= budget.per_call_bytes);
    assert!(r2_tools[2].len() + r2_tools[3].len() <= budget.total_bytes);

    // Request 4 (Turn 2, Round 1): Turn 2's fresh tool output must be preserved (never starved by Turn 1).
    let r4_tools: Vec<&str> = reqs[4]["messages"]
        .as_array()
        .expect("req 4 messages")
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(unframed)
        .collect();
    assert_eq!(r4_tools.len(), 5);
    let newest_t2_tool = r4_tools[4];
    assert!(
        newest_t2_tool.starts_with("turn2_r0_a.txt:"),
        "expected fresh Turn 2 output to be preserved, got: {newest_t2_tool}"
    );
    assert!(newest_t2_tool.len() <= budget.per_call_bytes);
    // Earlier Turn 1 outputs must yield budget and be omitted once total_bytes is exhausted.
    let omitted_count = r4_tools[..4]
        .iter()
        .filter(|c| c.starts_with(TOOL_OUTPUT_OMITTED_PREFIX))
        .count();
    assert!(
        omitted_count >= 3,
        "expected at least 3 older Turn 1 outputs omitted, got {omitted_count}"
    );
    let kept_bytes: usize = r4_tools
        .iter()
        .filter(|c| !c.starts_with(TOOL_OUTPUT_OMITTED_PREFIX))
        .map(|c| c.len())
        .sum();
    assert!(
        kept_bytes <= budget.total_bytes,
        "kept bytes {kept_bytes} exceeded total budget {}",
        budget.total_bytes
    );

    handle.shutdown();
    server_task.abort();
}

/// Length of the shared byte prefix of two serialized prompts.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// Issue #529: once the budget is exceeded, consecutive rounds must still share
/// their prompt prefix, so that provider-side prefix caching keeps working.
#[tokio::test]
async fn long_tool_loop_keeps_prompt_prefix_cacheable_after_budget_is_exceeded() {
    const TOOL_ROUNDS: usize = 10;

    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let prompts_srv = Arc::clone(&prompts);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock openai");
    let addr = listener.local_addr().expect("mock openai addr");

    // Mock with automatic prefix caching: `cached_tokens` is the part of the prompt
    // that is byte-identical to the previous request, counting bytes as tokens.
    let server_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = read_http_json_body(&mut socket).await;
            let prompt = body["messages"].to_string();
            let mut prompts = prompts_srv.lock().await;
            let round = prompts.len();
            let cached = prompts
                .last()
                .map_or(0, |previous| common_prefix_len(previous, &prompt));
            let delta = if round < TOOL_ROUNDS {
                serde_json::json!({"tool_calls": [{
                    "index": 0,
                    "id": format!("call_{round}"),
                    "type": "function",
                    "function": {
                        "name": "bulk__read_file",
                        "arguments": format!("{{\"path\":\"file_{round}.txt\"}}"),
                    }
                }]})
            } else {
                serde_json::json!({"content": "Done."})
            };
            let finish = if round < TOOL_ROUNDS {
                "tool_calls"
            } else {
                "stop"
            };
            let event = serde_json::json!({
                "id": "c",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                "usage": {
                    "prompt_tokens": prompt.len(),
                    "completion_tokens": 1,
                    "prompt_tokens_details": {"cached_tokens": cached}
                }
            });
            prompts.push(prompt);
            drop(prompts);
            let sse = format!("data: {event}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len(),
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("in-memory store"));
    // Each output is about 4 KiB, so the total holds four of the ten rounds.
    let engine_cfg = EngineConfig {
        auto_detect_local: false,
        max_tool_rounds: TOOL_ROUNDS + 1,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
    .with_tool_output_budget(ToolOutputBudget::new(5_000, 17_000));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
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
            api_key: SecretKey::new("sk-test-prefix"),
        })
        .expect("set api key");
    handle
        .send(AppCommand::SaveMcpServer {
            config: large_output_mcp_config("bulk"),
        })
        .expect("save mcp");
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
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

    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            content: "Read ten files".to_owned(),
            attachments: vec![],
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");
    let usage = recv_until(&mut rx, Duration::from_secs(30), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } => {
            let _ = handle.send(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id: tool_call.id,
                always_allow: false,
                shown_definition: None,
            });
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            usage,
            ..
        } if conversation_id == conv_id => Some(usage.expect("usage")),
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        _ => None,
    })
    .await;

    let cached_percent = usage.cached_tokens * 100 / usage.input_tokens;
    println!("cached share of the tool loop: {cached_percent}%");

    // Without the closing bracket, an append-only prompt extends the previous one.
    // Later requests on the same mock (auto-title) are not part of the loop.
    let prompts = prompts.lock().await;
    let rewritten: Vec<usize> = prompts[..=TOOL_ROUNDS]
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| !pair[1].starts_with(pair[0].trim_end_matches(']')))
        .map(|(idx, _)| idx + 1)
        .collect();
    assert_eq!(rewritten, [5, 8], "requests that rewrote earlier history");

    // Counting only full-size tool outputs, the ten rounds send 1+2+3+4+2+3+4+2+3+4 = 28 of them
    // and 16 are unchanged (57%). Shrinking the oldest output every round gives 17%.
    assert!(
        cached_percent >= 50,
        "cached share of the tool loop is only {cached_percent}%"
    );

    handle.shutdown();
    server_task.abort();
}
