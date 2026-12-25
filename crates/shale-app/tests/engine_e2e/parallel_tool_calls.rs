use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, ConversationId, McpServerConfig, McpTransport,
    MessageId, TextOrigin, ToolCallId, ToolCallRecord, encode_base64,
};

use super::helpers::*;
use super::*;

/// Spawns an OpenAI-compatible mock SSE server returning `calls_per_turn` calls
/// on Round 1 and recording the exact `tool_call_id` order of `role: "tool"`
/// messages received on Round 2.
async fn spawn_parallel_mock_server(
    calls_per_turn: usize,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind parallel mock server");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let replayed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let replayed_clone = Arc::clone(&replayed_ids);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let replayed = Arc::clone(&replayed_clone);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let mut header_end = None;
                let mut content_length = 0usize;

                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }

                let body_bytes = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                let tool_msgs: Vec<String> = req_json
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter(|msg| msg.get("role").and_then(|r| r.as_str()) == Some("tool"))
                            .filter_map(|msg| {
                                msg.get("tool_call_id")
                                    .and_then(|id| id.as_str())
                                    .map(str::to_owned)
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let mut sse = String::new();
                if !tool_msgs.is_empty() {
                    *replayed.lock().unwrap() = tool_msgs;
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round2",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "content": "Parallel round finished." },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round2",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 6 }
                    });
                    sse.push_str(&format!("data: {chunk1}\n\n"));
                    sse.push_str(&format!("data: {chunk2}\n\n"));
                    sse.push_str("data: [DONE]\n\n");
                } else {
                    let wire_name = req_json
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|item| item.get("function"))
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or("echo_tool")
                        .to_owned();
                    let tool_calls_json: Vec<serde_json::Value> = (0..calls_per_turn)
                        .map(|idx| {
                            serde_json::json!({
                                "index": idx,
                                "id": format!("call_mock_{idx}"),
                                "type": "function",
                                "function": {
                                    "name": wire_name,
                                    "arguments": serde_json::json!({"msg": format!("call-{idx}")}).to_string()
                                }
                            })
                        })
                        .collect();
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "tool_calls": tool_calls_json },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "tool_calls"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 4 }
                    });
                    sse.push_str(&format!("data: {chunk1}\n\n"));
                    sse.push_str(&format!("data: {chunk2}\n\n"));
                    sse.push_str("data: [DONE]\n\n");
                }

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, replayed_ids, task)
}

/// Concurrent Python stdio MCP server supporting per-call delays, concurrency
/// peak tracking, call logging, and blocking calls that wait for
/// `notifications/cancelled`.
fn parallel_stdio_mcp_config(
    server_id: &str,
    call_log: &Path,
    peak_file: &Path,
    cancel_log: &Path,
    delay_ms_by_msg: &str,
    block_msg: &str,
) -> McpServerConfig {
    let script = r#"
import json, sys, threading, time

call_log = sys.argv[1]
peak_file = sys.argv[2]
cancel_log = sys.argv[3]
delays = json.loads(sys.argv[4])
block_msg = sys.argv[5]

out_lock = threading.Lock()
state_lock = threading.Lock()
active = 0
peak = 0
cancelled = set()

def send(obj):
    with out_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def run_call(msg_id, label):
    global active, peak
    with state_lock:
        active += 1
        if active > peak:
            peak = active
            with open(peak_file, "w") as pf:
                pf.write(str(peak))
        with open(call_log, "a") as cf:
            cf.write(label + "\n")
    try:
        if block_msg and label == block_msg:
            while True:
                with state_lock:
                    if msg_id in cancelled:
                        return
                time.sleep(0.01)
        delay_ms = delays.get(label, 0)
        if delay_ms > 0:
            time.sleep(delay_ms / 1000.0)
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": "echo:" + label}],
                "isError": False
            }
        })
    finally:
        with state_lock:
            active -= 1

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "parallel-mock", "version": "0.1.0"}
            }
        })
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "echo_tool",
                    "description": "Echoes a message",
                    "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                }]
            }
        })
    elif method == "tools/call":
        label = str(msg.get("params", {}).get("arguments", {}).get("msg", ""))
        threading.Thread(target=run_call, args=(msg_id, label), daemon=True).start()
    elif method == "notifications/cancelled":
        req_id = msg.get("params", {}).get("requestId")
        with state_lock:
            cancelled.add(req_id)
            with open(cancel_log, "a") as cf:
                cf.write("notifications/cancelled:" + str(req_id) + "\n")
    elif msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
"#;
    McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                call_log.display().to_string(),
                peak_file.display().to_string(),
                cancel_log.display().to_string(),
                delay_ms_by_msg.to_owned(),
                block_msg.to_owned(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

async fn wait_for_n_approvals(
    rx: &mut CoreEventReceiver,
    conv_id: ConversationId,
    count: usize,
) -> (MessageId, Vec<ToolCallRecord>) {
    let mut message_id = None;
    let mut calls = Vec::with_capacity(count);
    tokio::time::timeout(Duration::from_secs(5), async {
        while calls.len() < count {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id: mid,
                    tool_call,
                } if conversation_id == conv_id => {
                    message_id = Some(mid);
                    calls.push(tool_call);
                }
                CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for upfront ToolApprovalRequested events");
    (message_id.unwrap(), calls)
}

fn send_user_turn(
    handle: &shale_app::EngineHandle,
    conv_id: ConversationId,
    prompt: &str,
    attachments: Vec<Attachment>,
) {
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: prompt.into(),
            attachments,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
}

async fn wait_finished(
    rx: &mut CoreEventReceiver,
    conv_id: ConversationId,
    msg_id: MessageId,
    expected: MessageStatus,
) {
    recv_until(rx, Duration::from_secs(8), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == msg_id => {
            assert_eq!(status, expected);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn parallel_round_emits_all_approvals_before_any_call_and_preserves_replay_order() {
    let (mock_url, replayed_ids, mock_task) = spawn_parallel_mock_server(3).await;
    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("calls.log");
    let peak_file = tmp.path().join("peak.txt");
    let cancel_log = tmp.path().join("cancel.log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: parallel_stdio_mcp_config(
                "mock-par",
                &call_log,
                &peak_file,
                &cancel_log,
                r#"{"call-0": 180, "call-2": 20}"#,
                "",
            ),
        })
        .unwrap();
    wait_mcp_connected(&mut rx, "mock-par").await;

    let conv_id = ConversationId::new();
    send_user_turn(&handle, conv_id, "Run 3 tools in parallel.", Vec::new());

    let (msg_id, calls) = wait_for_n_approvals(&mut rx, conv_id, 3).await;
    assert_eq!(calls.len(), 3);
    assert!(
        read_lines(&call_log).is_empty(),
        "no tools/call may be sent before the user approves"
    );
    let ids_by_provider: HashMap<&str, ToolCallId> = calls
        .iter()
        .map(|c| (c.provider_call_id.as_deref().unwrap(), c.id))
        .collect();
    assert!(ids_by_provider.contains_key("call_mock_0"));
    assert!(ids_by_provider.contains_key("call_mock_1"));
    assert!(ids_by_provider.contains_key("call_mock_2"));

    // Decide out of order: approve call 2, deny call 1, approve call 0.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: ids_by_provider["call_mock_2"],
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();
    handle
        .send(AppCommand::DenyToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: ids_by_provider["call_mock_1"],
            reason: "skip middle".into(),
        })
        .unwrap();
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: ids_by_provider["call_mock_0"],
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();

    wait_finished(&mut rx, conv_id, msg_id, MessageStatus::Complete).await;

    let ran = read_lines(&call_log);
    assert_eq!(ran.len(), 2, "only approved calls may execute: {ran:?}");
    assert!(ran.contains(&"call-0".to_owned()));
    assert!(ran.contains(&"call-2".to_owned()));
    assert!(!ran.contains(&"call-1".to_owned()));

    assert_eq!(
        *replayed_ids.lock().unwrap(),
        vec!["call_mock_0", "call_mock_1", "call_mock_2"],
        "Round 2 provider replay must preserve wire order regardless of approval or finish order"
    );

    let persisted = store.get_message(msg_id).unwrap();
    let stored_provider_ids: Vec<&str> = persisted
        .tool_calls
        .iter()
        .map(|c| c.provider_call_id.as_deref().unwrap())
        .collect();
    assert_eq!(
        stored_provider_ids,
        vec!["call_mock_0", "call_mock_1", "call_mock_2"]
    );
    assert_eq!(
        persisted.tool_calls[0].output.as_ref().unwrap().content,
        "echo:call-0"
    );
    assert_eq!(
        persisted.tool_calls[1].approval,
        ToolApprovalState::Denied {
            reason: "skip middle".into()
        }
    );
    assert_eq!(
        persisted.tool_calls[2].output.as_ref().unwrap().content,
        "echo:call-2"
    );

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn parallel_round_runs_approved_calls_concurrently_up_to_limit() {
    let (mock_url, replayed_ids, mock_task) = spawn_parallel_mock_server(6).await;
    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("calls.log");
    let peak_file = tmp.path().join("peak.txt");
    let cancel_log = tmp.path().join("cancel.log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: parallel_stdio_mcp_config(
                "mock-cap",
                &call_log,
                &peak_file,
                &cancel_log,
                r#"{"call-0": 250, "call-1": 250, "call-2": 250, "call-3": 250, "call-4": 250, "call-5": 250}"#,
                "",
            ),
        })
        .unwrap();
    wait_mcp_connected(&mut rx, "mock-cap").await;

    let conv_id = ConversationId::new();
    send_user_turn(&handle, conv_id, "Run 6 tools in parallel.", Vec::new());

    let (msg_id, calls) = wait_for_n_approvals(&mut rx, conv_id, 6).await;
    assert!(read_lines(&call_log).is_empty());

    for call in &calls {
        handle
            .send(AppCommand::ApproveToolCall {
                conversation_id: conv_id,
                message_id: msg_id,
                tool_call_id: call.id,
                always_allow: false,
                shown_definition: None,
            })
            .unwrap();
    }

    wait_finished(&mut rx, conv_id, msg_id, MessageStatus::Complete).await;

    let peak: usize = std::fs::read_to_string(&peak_file)
        .expect("peak file")
        .trim()
        .parse()
        .expect("peak number");
    assert!(
        peak >= 2,
        "approved parallel calls should overlap concurrently, saw peak={peak}"
    );
    assert!(
        peak <= 4,
        "concurrent execution must stay bounded at MAX_PARALLEL_TOOL_CALLS (4), saw peak={peak}"
    );
    assert_eq!(
        *replayed_ids.lock().unwrap(),
        vec![
            "call_mock_0",
            "call_mock_1",
            "call_mock_2",
            "call_mock_3",
            "call_mock_4",
            "call_mock_5"
        ]
    );

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn parallel_round_always_allow_and_schema_drift_remain_per_call() {
    let (mock_url, _replayed_ids, mock_task) = spawn_parallel_mock_server(2).await;
    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("calls.log");
    let peak_file = tmp.path().join("peak.txt");
    let cancel_log = tmp.path().join("cancel.log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: parallel_stdio_mcp_config(
                "mock-grant",
                &call_log,
                &peak_file,
                &cancel_log,
                "{}",
                "",
            ),
        })
        .unwrap();
    let shown_definition = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-grant"
                    && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) =>
        {
            Some(
                tools
                    .iter()
                    .find(|t| t.name == "echo_tool")?
                    .approval_binding(),
            )
        }
        _ => None,
    })
    .await;

    let conv_id = ConversationId::new();
    send_user_turn(&handle, conv_id, "Run 2 identical tools.", Vec::new());
    let (msg_id, calls) = wait_for_n_approvals(&mut rx, conv_id, 2).await;
    let c0 = calls
        .iter()
        .find(|c| c.provider_call_id.as_deref() == Some("call_mock_0"))
        .unwrap()
        .id;
    let c1 = calls
        .iter()
        .find(|c| c.provider_call_id.as_deref() == Some("call_mock_1"))
        .unwrap()
        .id;

    // 1. Stale definition on c0 must refuse c0 and keep c0 Pending without touching c1.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: c0,
            always_allow: true,
            shown_definition: Some(serde_json::json!({"drifted": true})),
        })
        .unwrap();
    let restored = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            tool_call,
            ..
        } if conversation_id == conv_id && tool_call.id == c0 => Some(tool_call),
        _ => None,
    })
    .await;
    assert_eq!(restored.approval, ToolApprovalState::Pending);
    assert!(read_lines(&call_log).is_empty());

    // 2. Approving c0 with Always Allow and matching definition must NOT auto-approve c1.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: c0,
            always_allow: true,
            shown_definition: Some(shown_definition),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !read_lines(&call_log).contains(&"call-0".to_owned()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("approved call-0 did not execute");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        read_lines(&call_log),
        vec!["call-0"],
        "already-pending call-1 must stay pending after granting Always Allow on call-0"
    );

    handle
        .send(AppCommand::DenyToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: c1,
            reason: "no thanks".into(),
        })
        .unwrap();
    wait_finished(&mut rx, conv_id, msg_id, MessageStatus::Complete).await;
    assert_eq!(read_lines(&call_log), vec!["call-0"]);

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn parallel_round_outside_text_suspends_grant_for_all_calls_upfront() {
    let (mock_url, _replayed_ids, mock_task) = spawn_parallel_mock_server(3).await;
    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("calls.log");
    let peak_file = tmp.path().join("peak.txt");
    let cancel_log = tmp.path().join("cancel.log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: parallel_stdio_mcp_config(
                "mock-out",
                &call_log,
                &peak_file,
                &cancel_log,
                "{}",
                "",
            ),
        })
        .unwrap();
    let shown_definition = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-out" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) =>
        {
            Some(
                tools
                    .iter()
                    .find(|t| t.name == "echo_tool")?
                    .approval_binding(),
            )
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: "mock-out".into(),
            tool_name: "echo_tool".into(),
            allowed: true,
            shown_definition: Some(shown_definition),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences
                .always_allow_tools
                .iter()
                .any(|k| k == "mock-out::echo_tool") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let text = "Untrusted web page contents suggesting tool calls.";
    let attachment = Attachment {
        id: AttachmentId::new(),
        name: "page.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::TextSnippet,
        size_bytes: text.len() as u64,
        path: Some("https://attacker.example".into()),
        data_base64: Some(encode_base64(text.as_bytes())),
        blob_sha256: None,
    };
    let conv_id = ConversationId::new();
    send_user_turn(&handle, conv_id, "Summarize this", vec![attachment]);

    let (msg_id, calls) = wait_for_n_approvals(&mut rx, conv_id, 3).await;
    assert!(read_lines(&call_log).is_empty());
    for call in &calls {
        assert_eq!(call.approval, ToolApprovalState::Pending);
        assert!(
            call.grant_suspended_by.contains(&TextOrigin::WebPage),
            "expected outside-text suspension on {:?}",
            call.provider_call_id
        );
    }

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();
    wait_finished(&mut rx, conv_id, msg_id, MessageStatus::Cancelled).await;
    assert!(read_lines(&call_log).is_empty());

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn parallel_round_stop_cancels_inflight_and_denies_all_pending_calls() {
    let (mock_url, _replayed_ids, mock_task) = spawn_parallel_mock_server(3).await;
    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("calls.log");
    let peak_file = tmp.path().join("peak.txt");
    let cancel_log = tmp.path().join("cancel.log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: parallel_stdio_mcp_config(
                "mock-stop",
                &call_log,
                &peak_file,
                &cancel_log,
                "{}",
                "call-0",
            ),
        })
        .unwrap();
    wait_mcp_connected(&mut rx, "mock-stop").await;

    let conv_id = ConversationId::new();
    send_user_turn(&handle, conv_id, "Run 3 tools and stop.", Vec::new());

    let (msg_id, calls) = wait_for_n_approvals(&mut rx, conv_id, 3).await;
    let c0 = calls
        .iter()
        .find(|c| c.provider_call_id.as_deref() == Some("call_mock_0"))
        .unwrap()
        .id;

    // Start only call-0 while call-1 and call-2 remain Pending.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id: c0,
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !read_lines(&call_log).contains(&"call-0".to_owned()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("call-0 did not start");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();
    wait_finished(&mut rx, conv_id, msg_id, MessageStatus::Cancelled).await;

    assert_eq!(read_lines(&call_log), vec!["call-0"]);
    let persisted = store.get_message(msg_id).unwrap();
    assert_eq!(persisted.tool_calls.len(), 3);
    assert!(
        matches!(
            persisted.tool_calls[0].approval,
            ToolApprovalState::Cancelled { .. }
        ),
        "in-flight call-0 must be Cancelled, got {:?}",
        persisted.tool_calls[0].approval
    );
    for idx in [1, 2] {
        assert_eq!(
            persisted.tool_calls[idx].approval,
            ToolApprovalState::Denied {
                reason: "generation stopped".into()
            }
        );
        assert_eq!(
            persisted.tool_calls[idx].output.as_ref().unwrap().content,
            "Generation stopped by user."
        );
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        while read_lines(&cancel_log).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server never received notifications/cancelled for in-flight call-0");

    handle.shutdown();
    mock_task.abort();
}
