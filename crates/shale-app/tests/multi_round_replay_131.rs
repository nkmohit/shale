//! End-to-end regression tests for Issue #131:
//! Multi-round tool turns persisted to SQLite must replay on subsequent user
//! turns in exact chronological order (assistant round 1 -> tool results 1 ->
//! assistant round 2 -> tool results 2 -> final assistant answer) and preserve
//! provider replay metadata (such as Gemini 3 `thoughtSignature`).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, ConversationId, CoreEvent, McpServerConfig, McpServerStatus, McpTransport,
    MessageStatus, ModelParams, NotificationLevel, ProviderConfig, ProviderKind, SecretKey,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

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

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 6,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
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

fn two_tool_stdio_mcp_config(server_id: &str) -> McpServerConfig {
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
                "serverInfo": {"name": "mock-fs", "version": "0.1.0"}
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
                    },
                    {
                        "name": "grep",
                        "description": "Search files",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"pattern": {"type": "string"}}
                        }
                    }
                ]
            }
        }
    elif method == "tools/call":
        name = msg.get("params", {}).get("name")
        if name == "read_file":
            text = 'name = "shale"'
        elif name == "grep":
            text = "src/main.rs:1: shale"
        else:
            text = f"unknown:{name}"
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"content": [{"type": "text", "text": text}], "isError": False}
        }
    elif msg_id is not None:
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec!["-u".to_owned(), "-c".to_owned(), script.to_owned()],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

async fn connect_mcp(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    cfg: McpServerConfig,
) {
    let server_id = cfg.id.clone();
    handle
        .send(AppCommand::SaveMcpServer { config: cfg })
        .expect("save mcp");
    recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(c, st)| {
                c.id == server_id && matches!(st, McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .filter(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID)
                .count()
                >= 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn e2e_openai_multi_round_tool_turn_replays_chronologically_on_next_user_turn() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let call_num = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cap_clone = Arc::clone(&captured);
    let cnt_clone = Arc::clone(&call_num);
    let mock_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_clone);
            let cnt = Arc::clone(&cnt_clone);
            tokio::spawn(async move {
                let body = read_http_json_body(&mut socket).await;
                cap.lock().await.push(body);
                let n = cnt.fetch_add(1, Ordering::SeqCst);
                let sse = match n {
                    0 => concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Read first.\",\"content\":\"Checking Cargo.toml.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_r0\",\"type\":\"function\",\"function\":{\"name\":\"fs__read_file\",\"arguments\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    1 => concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Now grepping.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_r1\",\"type\":\"function\",\"function\":{\"name\":\"fs__grep\",\"arguments\":\"{\\\"pattern\\\":\\\"shale\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    2 => concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Final answer: found at src/main.rs:1.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    _ => concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Follow-up acknowledged.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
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
            api_key: SecretKey::new("sk-test"),
        })
        .expect("set key");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.kind == ProviderKind::OpenAi) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    connect_mcp(&handle, &mut rx, two_tool_stdio_mcp_config("fs")).await;

    let conv_id = ConversationId::new();

    // Turn 1: triggers 2 tool rounds + final answer, auto-approving each tool call.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Read Cargo.toml then grep for shale".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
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
        CoreEvent::StreamError { error, .. } => panic!("stream error during turn 1: {error}"),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("engine error during turn 1: {title}: {message}"),
        _ => None,
    })
    .await;

    // Verify SQLite persisted round metadata on both tool calls.
    let persisted = store.get_message(turn1_msg_id).expect("persisted message");
    assert_eq!(persisted.tool_calls.len(), 2);
    assert_eq!(persisted.tool_calls[0].round_index, Some(0));
    assert_eq!(persisted.tool_calls[1].round_index, Some(1));
    let r0_slice = &persisted.content[persisted.tool_calls[0].round_content_start.unwrap()
        ..persisted.tool_calls[0].round_content_end.unwrap()];
    let r1_slice = &persisted.content[persisted.tool_calls[1].round_content_start.unwrap()
        ..persisted.tool_calls[1].round_content_end.unwrap()];
    assert_eq!(r0_slice, "Checking Cargo.toml.");
    assert_eq!(r1_slice, "Now grepping.");
    assert!(persisted.reasoning_origin.is_some());

    // Turn 2: follow-up user message loads history from SQLite.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(turn1_msg_id),
            content: "Thanks, follow-up question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn 2");

    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id != turn1_msg_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("stream error during turn 2: {error}"),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("engine error during turn 2: {title}: {message}"),
        _ => None,
    })
    .await;

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 4, "3 rounds in turn 1 + 1 round in turn 2");
    // Issue #444: the same provider card gets its reasoning back, both within the
    // tool loop and from the saved history.
    for req in &reqs[1..] {
        assert_eq!(req["messages"][1]["reasoning_content"], "Read first.");
    }
    let turn2_msgs = reqs[3]["messages"].as_array().expect("turn 2 messages");
    assert_eq!(
        turn2_msgs.len(),
        7,
        "Turn 2 must replay exact chronological rounds, got: {turn2_msgs:#?}"
    );
    assert_eq!(turn2_msgs[0]["role"], "user");
    assert_eq!(
        turn2_msgs[0]["content"],
        "Read Cargo.toml then grep for shale"
    );
    assert_eq!(turn2_msgs[1]["role"], "assistant");
    assert_eq!(turn2_msgs[1]["content"], "Checking Cargo.toml.");
    assert_eq!(turn2_msgs[1]["tool_calls"][0]["id"], "call_r0");
    assert_eq!(turn2_msgs[2]["role"], "tool");
    assert_eq!(turn2_msgs[2]["tool_call_id"], "call_r0");
    assert_eq!(
        turn2_msgs[2]["content"],
        shale_core::OutsideText {
            origin: shale_core::TextOrigin::ToolResult,
            name: "read_file",
            text: "name = \"shale\"",
        }
        .framed()
    );
    assert_eq!(turn2_msgs[3]["role"], "assistant");
    assert_eq!(turn2_msgs[3]["content"], "Now grepping.");
    assert_eq!(turn2_msgs[3]["tool_calls"][0]["id"], "call_r1");
    assert_eq!(turn2_msgs[4]["role"], "tool");
    assert_eq!(turn2_msgs[4]["tool_call_id"], "call_r1");
    assert_eq!(
        turn2_msgs[4]["content"],
        shale_core::OutsideText {
            origin: shale_core::TextOrigin::ToolResult,
            name: "grep",
            text: "src/main.rs:1: shale",
        }
        .framed()
    );
    assert_eq!(turn2_msgs[5]["role"], "assistant");
    assert_eq!(
        turn2_msgs[5]["content"],
        "Final answer: found at src/main.rs:1."
    );
    assert!(turn2_msgs[5].get("tool_calls").is_none());
    assert_eq!(turn2_msgs[6]["role"], "user");
    assert_eq!(turn2_msgs[6]["content"], "Thanks, follow-up question");

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn e2e_gemini3_multi_round_persists_thought_signatures_across_turns() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let call_num = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cap_clone = Arc::clone(&captured);
    let cnt_clone = Arc::clone(&call_num);
    let mock_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_clone);
            let cnt = Arc::clone(&cnt_clone);
            tokio::spawn(async move {
                let body = read_http_json_body(&mut socket).await;
                cap.lock().await.push(body);
                let n = cnt.fetch_add(1, Ordering::SeqCst);
                let sse = match n {
                    0 => {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Reading file.\"},{\"functionCall\":{\"name\":\"fs__read_file\",\"args\":{\"path\":\"Cargo.toml\"}},\"thoughtSignature\":\"sig_e2e_r0\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                    }
                    1 => {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Grepping.\"},{\"functionCall\":{\"name\":\"fs__grep\",\"args\":{\"pattern\":\"shale\"}},\"thoughtSignature\":\"sig_e2e_r1\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                    }
                    2 => {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Done: found it.\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                    }
                    _ => {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"More details.\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Google);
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
            provider: ProviderKind::Google,
            account,
            api_key: SecretKey::new("gem-test"),
        })
        .expect("set key");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.kind == ProviderKind::Google) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    connect_mcp(&handle, &mut rx, two_tool_stdio_mcp_config("fs")).await;

    let conv_id = ConversationId::new();

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Inspect repo".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Google,
            model_id: "gemini-3-pro-preview".into(),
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
        CoreEvent::StreamError { error, .. } => panic!("stream error during turn 1: {error}"),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("engine error during turn 1: {title}: {message}"),
        _ => None,
    })
    .await;

    // Verify thoughtSignature persisted to SQLite on both tool calls.
    let persisted = store.get_message(turn1_msg_id).expect("persisted message");
    assert_eq!(persisted.tool_calls.len(), 2);
    assert_eq!(
        persisted.tool_calls[0]
            .provider_state
            .as_ref()
            .and_then(|s| s.get("thoughtSignature"))
            .and_then(Value::as_str),
        Some("sig_e2e_r0")
    );
    assert_eq!(
        persisted.tool_calls[1]
            .provider_state
            .as_ref()
            .and_then(|s| s.get("thoughtSignature"))
            .and_then(Value::as_str),
        Some("sig_e2e_r1")
    );

    // Turn 2: reload from SQLite and verify native Gemini 3 functionCall + thoughtSignature replay.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(turn1_msg_id),
            content: "Explain more".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Google,
            model_id: "gemini-3-pro-preview".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn 2");

    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id != turn1_msg_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("stream error during turn 2: {error}"),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("engine error during turn 2: {title}: {message}"),
        _ => None,
    })
    .await;

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 4);
    let contents = reqs[3]["contents"].as_array().expect("turn 2 contents");
    assert_eq!(
        contents.len(),
        7,
        "Turn 2 must replay exact chronological Gemini 3 rounds, got: {contents:#?}"
    );
    assert_eq!(contents[0]["role"], "user");
    assert_eq!(contents[0]["parts"][0]["text"], "Inspect repo");
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"][0]["text"], "Reading file.");
    assert_eq!(
        contents[1]["parts"][1]["functionCall"]["name"],
        "fs__read_file"
    );
    assert_eq!(contents[1]["parts"][1]["thoughtSignature"], "sig_e2e_r0");
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["name"],
        "fs__read_file"
    );
    assert_eq!(contents[3]["role"], "model");
    assert_eq!(contents[3]["parts"][0]["text"], "Grepping.");
    assert_eq!(contents[3]["parts"][1]["functionCall"]["name"], "fs__grep");
    assert_eq!(contents[3]["parts"][1]["thoughtSignature"], "sig_e2e_r1");
    assert_eq!(contents[4]["role"], "user");
    assert_eq!(
        contents[4]["parts"][0]["functionResponse"]["name"],
        "fs__grep"
    );
    assert_eq!(contents[5]["role"], "model");
    assert_eq!(contents[5]["parts"][0]["text"], "Done: found it.");
    assert_eq!(contents[6]["role"], "user");
    assert_eq!(contents[6]["parts"][0]["text"], "Explain more");

    handle.shutdown();
    mock_task.abort();
}

/// Issue #554: throughput covers only the time the model was streaming, so waiting for tool
/// approval between two rounds must not lower it.
#[tokio::test]
async fn approval_wait_between_tool_rounds_does_not_lower_throughput() {
    const APPROVAL_WAIT: Duration = Duration::from_millis(1_500);
    const TOKENS_PER_ROUND: u64 = 20;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mock_task = tokio::spawn(async move {
        let mut round = 0;
        while let Ok((mut socket, _)) = listener.accept().await {
            read_http_json_body(&mut socket).await;
            let tail = if round == 0 {
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_r0\",\"type\":\"function\",\"function\":{\"name\":\"fs__read_file\",\"arguments\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                )
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
            };
            let text = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"word \"}}]}\n\n";
            let usage = format!(
                "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":{TOKENS_PER_ROUND}}}}}\n\ndata: [DONE]\n\n"
            );
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            socket.write_all(head.as_bytes()).await.expect("head");
            for _chunk in 0..3 {
                socket.write_all(text.as_bytes()).await.expect("text");
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            socket.write_all(tail.as_bytes()).await.expect("tail");
            socket.write_all(usage.as_bytes()).await.expect("usage");
            round += 1;
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = format!("http://{addr}/v1");
    cfg.enabled = true;
    let base_url = cfg.base_url.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .expect("save provider");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.base_url == base_url) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    connect_mcp(&handle, &mut rx, two_tool_stdio_mcp_config("fs")).await;

    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Read Cargo.toml".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "local-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn");

    let (message_id, tool_call_id) = recv_until(&mut rx, Duration::from_secs(15), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            message_id,
            tool_call,
            ..
        } => Some((message_id, tool_call.id)),
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        _ => None,
    })
    .await;
    tokio::time::sleep(APPROVAL_WAIT).await;
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id,
            tool_call_id,
            always_allow: false,
            shown_definition: None,
        })
        .expect("approve");

    let latency = recv_until(&mut rx, Duration::from_secs(15), |ev| match ev {
        CoreEvent::StreamFinished {
            status: MessageStatus::Complete,
            latency,
            ..
        } => Some(latency.expect("latency")),
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        _ => None,
    })
    .await;

    // The turn's duration still includes the wait, its throughput does not.
    let wait_ms = APPROVAL_WAIT.as_millis() as u64;
    assert!(latency.total_ms >= latency.ttft_ms + wait_ms, "{latency:?}");
    let with_wait =
        (2 * TOKENS_PER_ROUND) as f64 * 1000.0 / (latency.total_ms - latency.ttft_ms) as f64;
    assert!(
        latency.tokens_per_sec > 2.0 * with_wait,
        "{latency:?} must exceed the rate over the whole turn ({with_wait:.1})"
    );

    handle.shutdown();
    mock_task.abort();
}
