//! End-to-end test for issue #479: an image returned by an MCP tool reaches a
//! vision model on the next round, is stored, and is described in text to a
//! model without vision.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, ConversationId, CoreEvent, McpServerConfig, McpServerStatus, McpTransport,
    MessageStatus, ModelParams, ProviderConfig, ProviderKind, SecretKey,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// 1x1 transparent PNG.
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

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

fn screenshot_mcp_config(server_id: &str) -> McpServerConfig {
    let script = r#"
import base64, json, struct, sys, zlib
png = base64.b64decode(sys.argv[1])
# A text chunk after the header, as cameras and editors write.
note = b"tEXtLocation\0GPS 52.52 13.40"
note = struct.pack(">I", len(note) - 4) + note + struct.pack(">I", zlib.crc32(note))
PNG = base64.b64encode(png[:33] + note + png[33:]).decode()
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
                "tools": [{
                    "name": "shot",
                    "description": "Take a screenshot",
                    "inputSchema": {"type": "object", "properties": {}}
                }]
            }
        }
    elif method == "tools/call":
        image = {"type": "image", "data": PNG, "mimeType": "image/png"}
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": {"content": [image]}}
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
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                PNG_BASE64.to_owned(),
            ],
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
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

/// Runs one turn in which `model_id` takes a screenshot, and returns the body of
/// the request that carried the result, the stored images, and the notices about images
/// that were not sent. The server refuses images with `refusal`, if there is one.
async fn screenshot_turn(
    model_id: &str,
    refusal: Option<&'static str>,
) -> (Value, Vec<String>, Vec<String>) {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let requests = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = read_http_json_body(&mut socket).await;
            let has_result = body["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|m| m["role"] == "tool"));
            let refusal = refusal.filter(|_| body.to_string().contains("image_url"));
            requests.lock().await.push(body);
            if let Some(message) = refusal {
                let error = serde_json::json!({"error": {"message": message}}).to_string();
                let response = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
                    error.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                continue;
            }
            let sse = if has_result {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Done.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"browser__shot\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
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
    connect_mcp(&handle, &mut rx, screenshot_mcp_config("browser")).await;

    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::None,
            conversation_id: conv_id,
            parent_id: None,
            content: "Take a screenshot".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: model_id.into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send");
    let mut notices = Vec::new();
    let message_id = recv_until(&mut rx, Duration::from_secs(15), |ev| match ev {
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
            message_id,
            status: MessageStatus::Complete,
            ..
        } => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        CoreEvent::Notification { title, message, .. } if title == "Image Not Sent" => {
            notices.push(message);
            None
        }
        _ => None,
    })
    .await;

    let stored = store.get_message(message_id).expect("stored message");
    let output = stored.tool_calls[0].output.as_ref().expect("output");
    let body = captured
        .lock()
        .await
        .iter()
        .rfind(|body| body.to_string().contains("tool_call_id"))
        .cloned()
        .expect("request with the tool result");
    server.abort();
    let stored = output
        .images()
        .map(|image| image.data_base64.to_string())
        .collect();
    (body, stored, notices)
}

#[tokio::test]
async fn tool_image_reaches_vision_models_and_is_described_to_others() {
    let (body, stored, notices) = screenshot_turn("gpt-4o", None).await;
    // Stored, shown and sent without the location in it.
    assert_eq!(stored, [PNG_BASE64]);
    assert!(notices.is_empty(), "{notices:?}");
    let last = body["messages"].as_array().and_then(|m| m.last());
    assert_eq!(
        last.expect("message")["content"][1]["image_url"]["url"],
        format!("data:image/png;base64,{PNG_BASE64}")
    );

    let (body, stored, notices) = screenshot_turn("gpt-3.5-turbo", None).await;
    assert_eq!(stored, [PNG_BASE64], "the user still sees the image");
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("gpt-3.5-turbo does not accept images"));
    let body = body.to_string();
    assert!(!body.contains(PNG_BASE64));
    assert!(body.contains("[image: image/png, 1x1, 70 bytes]"));
    assert!(body.contains("1 of 1 images from this tool call are not visible"));
}

#[tokio::test]
async fn the_user_is_told_when_the_provider_refuses_tool_images() {
    let refusal = "image input is not supported - hint: you may need to provide the mmproj";
    let (body, stored, notices) = screenshot_turn("gpt-4o", Some(refusal)).await;
    assert_eq!(stored, [PNG_BASE64]);
    assert!(!body.to_string().contains("image_url"));
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("refused images from tools"));
}
