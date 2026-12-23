//! End-to-end engine regression test for issue #470: images already stored in a conversation
//! must not be replayed to a model that is known to be text-only, while vision models and
//! models with unknown vision support still receive them.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, ConversationId, CoreEvent, MessageStatus,
    ModelParams, ProviderConfig, ProviderKind,
};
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

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 3,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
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

async fn read_http_request(socket: &mut TcpStream) -> (String, Value) {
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
    let headers_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = headers_str.lines().next().unwrap_or_default().to_string();
    let content_length = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = socket.read(&mut tmp).await.expect("read http body");
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = if content_length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&buf[header_end..header_end + content_length])
            .expect("valid JSON body")
    };
    (request_line, body)
}

async fn write_http_response(socket: &mut TcpStream, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket
        .write_all(resp.as_bytes())
        .await
        .expect("write HTTP response");
}

#[tokio::test]
async fn stored_images_are_withheld_only_from_known_text_only_models() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let captured = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let (req_line, body) = read_http_request(&mut socket).await;
                if req_line.starts_with("GET /v1/models") {
                    let models = json!({ "data": [
                        { "id": "sees", "capabilities": { "vision": true } },
                        { "id": "blind", "capabilities": { "vision": false } },
                        { "id": "mystery" }
                    ]})
                    .to_string();
                    write_http_response(&mut socket, "application/json", &models).await;
                } else {
                    captured.lock().await.push(body);
                    let sse = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    write_http_response(&mut socket, "text/event-stream", sse).await;
                }
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    let base_url = format!("http://{addr}/v1");
    cfg.base_url = base_url.clone();
    cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    // The store may keep the id of an existing row, so read it back.
    let provider_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.base_url == base_url)
            .map(|p| p.id),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(pid),
            models,
            ..
        } if pid == provider_id && models.len() == 3 => Some(()),
        _ => None,
    })
    .await;

    let image = Attachment {
        id: AttachmentId::new(),
        name: "shot.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 8,
        path: None,
        data_base64: Some("iVBORw0KGgo=".into()),
    };
    let conversation = ConversationId::new();
    // The image is attached on the first turn only; later turns replay it from history.
    let turns = [
        ("sees", vec![image], false),
        ("blind", Vec::new(), true),
        ("mystery", Vec::new(), false),
    ];
    for (model_id, attachments, expect_warning) in turns {
        handle
            .send(AppCommand::SendMessage {
                conversation_id: conversation,
                parent_id: None,
                content: "describe it".into(),
                attachments,
                provider_id: Some(provider_id),
                provider: ProviderKind::OpenAiCompatible,
                model_id: model_id.into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
        let mut warned = false;
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, .. } if title == "Images Not Sent" => {
                warned = true;
                None
            }
            CoreEvent::StreamFinished {
                conversation_id,
                status: MessageStatus::Complete,
                ..
            } if conversation_id == conversation => Some(()),
            _ => None,
        })
        .await;
        assert_eq!(warned, expect_warning, "{model_id}");
    }

    let recorded = captured.lock().await;
    let bodies: Vec<String> = recorded.iter().map(Value::to_string).collect();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[0].contains("image_url"), "vision model");
    assert!(!bodies[1].contains("image_url"), "text-only model");
    assert!(bodies[1].contains("does not accept images"));
    // The stored message still has its image, so an unknown model receives it.
    assert!(bodies[2].contains("image_url"), "unknown model");
}
