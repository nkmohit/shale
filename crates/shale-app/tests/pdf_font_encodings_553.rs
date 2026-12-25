//! End-to-end engine tests for Issue #553: PDF text that cannot be decoded is
//! reported to the user instead of being sent or indexed as glyph codes, while
//! attach-time ingestion keeps raw `application/pdf` bytes for native-PDF models.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, Attachment, AttachmentKind, ConversationId, CoreEvent, MessageStatus, ModelParams,
    NotificationLevel, ProviderConfig, ProviderKind,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

async fn recv_until<F, T>(rx: &mut shale_app::CoreEventReceiver, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(Duration::from_secs(10), async {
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

/// A page showing `opaque` in a font without any usable encoding, then `plain`.
fn write_pdf(path: &Path, opaque: &str, plain: &str) -> Vec<u8> {
    let codes: String = opaque
        .chars()
        .map(|ch| format!("{:04X}", u32::from(ch) - 29))
        .collect();
    let content = format!("BT /F1 12 Tf <{codes}> Tj T* /F2 12 Tf ({plain}) Tj ET");
    let pdf = format!(
        "%PDF-1.7\n1 0 obj\n<< /Type /Page /Contents 2 0 R /Resources << /Font << \
         /F1 << /Type /Font /Subtype /Type0 /Encoding /Identity-H >> \
         /F2 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>\nendobj\n\
         2 0 obj\n<< /Length {} >>\nstream\n{content}\nendstream\nendobj\n%%EOF\n",
        content.len()
    );
    let bytes = pdf.into_bytes();
    std::fs::write(path, &bytes).expect("write pdf");
    bytes
}

fn spawn_engine() -> (EngineHandle, shale_app::CoreEventReceiver, Arc<Store>) {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let (handle, rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            stream_persist_interval: Duration::from_millis(50),
            max_tool_rounds: 3,
            coalesce_window: Duration::from_millis(5),
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );
    (handle, rx, store)
}

async fn read_http_request(socket: &mut TcpStream) -> Value {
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
    if content_length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&buf[header_end..header_end + content_length])
            .expect("valid JSON body")
    }
}

async fn spawn_fallback_server() -> (SocketAddr, Arc<Mutex<Vec<Value>>>) {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let captured = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let body = read_http_request(&mut socket).await;
                if !body.to_string().contains("title for this conversation") {
                    captured.lock().await.push(body);
                }
                let sse = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                socket.write_all(resp.as_bytes()).await.expect("write sse");
            });
        }
    });
    (addr, captured)
}

async fn save_fallback_provider(
    handle: &EngineHandle,
    rx: &mut shale_app::CoreEventReceiver,
    base_url: String,
) -> ProviderConfig {
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = base_url.clone();
    config.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig { config })
        .expect("save provider");
    recv_until(rx, |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => {
            providers.into_iter().find(|p| p.base_url == base_url)
        }
        _ => None,
    })
    .await
}

async fn attach_pdf(
    handle: &EngineHandle,
    rx: &mut shale_app::CoreEventReceiver,
    path: &Path,
) -> Attachment {
    handle
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id: shale_core::WindowId::new(),
                conversation_id: None,
            },
            paths: vec![path.to_string_lossy().into_owned()],
        })
        .expect("send AttachFiles");
    recv_until(rx, |ev| match ev {
        CoreEvent::ContextAttachmentReady { attachment, .. } => Some(attachment),
        CoreEvent::ContextAttachmentFailed { error, .. } => panic!("not attached: {error}"),
        _ => None,
    })
    .await
}

async fn send_pdf_turn(
    handle: &EngineHandle,
    rx: &mut shale_app::CoreEventReceiver,
    provider: &ProviderConfig,
    attachment: Attachment,
) -> (ConversationId, Vec<(String, String)>) {
    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Summarize.".into(),
            attachments: vec![attachment],
            provider_id: Some(provider.id),
            provider: provider.kind,
            model_id: "local-text-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");
    let mut warnings = Vec::new();
    recv_until(rx, |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } => {
            warnings.push((title, message));
            None
        }
        CoreEvent::StreamFinished {
            conversation_id: conv,
            status: MessageStatus::Complete,
            ..
        } if conv == conversation_id => Some(()),
        CoreEvent::StreamError {
            conversation_id: conv,
            error,
            ..
        } if conv == conversation_id => panic!("stream failed: {error}"),
        _ => None,
    })
    .await;
    (conversation_id, warnings)
}

fn user_message_text(body: &Value) -> String {
    let messages = body["messages"].as_array().expect("messages array");
    let user = messages
        .iter()
        .find(|m| m["role"] == "user")
        .expect("user message");
    match &user["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("unexpected user content: {other}"),
    }
}

#[tokio::test]
async fn attaching_a_pdf_reports_text_it_cannot_decode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let opaque = dir.path().join("opaque.pdf");
    let partial = dir.path().join("partial.pdf");
    let opaque_bytes = write_pdf(&opaque, "Quarterly revenue grew", "p. 1");
    let partial_bytes = write_pdf(&partial, "Quarterly", "Readable caption text");
    let (addr, captured) = spawn_fallback_server().await;
    let (engine, mut rx, store) = spawn_engine();
    let provider = save_fallback_provider(&engine, &mut rx, format!("http://{addr}/v1")).await;

    // Attach preserves raw PDF bytes so native-PDF providers can read embedded fonts directly.
    let opaque_att = attach_pdf(&engine, &mut rx, &opaque).await;
    assert_eq!(opaque_att.mime_type, shale_core::PDF_MIME_TYPE);
    assert_eq!(opaque_att.kind, AttachmentKind::File);
    assert_eq!(
        opaque_att.data_base64,
        Some(shale_core::encode_base64(&opaque_bytes))
    );

    let (opaque_conv, opaque_warnings) =
        send_pdf_turn(&engine, &mut rx, &provider, opaque_att).await;
    assert!(
        opaque_warnings.iter().any(|(title, msg)| {
            title == "PDF Text Extraction Failed"
                && msg.contains("PDF uses embedded font encodings Shale can't decode")
        }),
        "missing warning: {opaque_warnings:?}"
    );

    let partial_att = attach_pdf(&engine, &mut rx, &partial).await;
    assert_eq!(partial_att.mime_type, shale_core::PDF_MIME_TYPE);
    assert_eq!(partial_att.kind, AttachmentKind::File);
    assert_eq!(
        partial_att.data_base64,
        Some(shale_core::encode_base64(&partial_bytes))
    );

    let (_, partial_warnings) = send_pdf_turn(&engine, &mut rx, &provider, partial_att).await;
    assert!(
        !partial_warnings
            .iter()
            .any(|(title, _)| title == "PDF Text Extraction Failed"),
        "unexpected extraction failure warning: {partial_warnings:?}"
    );

    let bodies = captured.lock().await;
    assert_eq!(bodies.len(), 2);

    let opaque_text = user_message_text(&bodies[0]);
    assert!(
        opaque_text.contains(
            "[PDF text could not be extracted from opaque.pdf: PDF uses embedded font encodings Shale can't decode.]"
        ),
        "unexpected opaque request text: {opaque_text}"
    );
    assert!(!opaque_text.contains("%PDF-"));
    assert!(!opaque_text.contains("Quarterly revenue grew"));

    // Stored message still keeps raw application/pdf bytes for switching back to a native model.
    let mut tree = store.load_tree(opaque_conv).expect("load tree");
    let lazy_user = tree
        .all_messages()
        .find(|m| m.role == shale_core::Role::User)
        .expect("stored user message");
    assert_eq!(
        lazy_user.attachments[0].mime_type,
        shale_core::PDF_MIME_TYPE
    );
    assert!(
        lazy_user.attachments[0].data_base64.is_none()
            && lazy_user.attachments[0].blob_sha256.is_some(),
        "loaded blob-backed attachment stays lazy"
    );
    store.hydrate_tree(&mut tree).expect("hydrate tree");
    let stored_user = tree
        .all_messages()
        .find(|m| m.role == shale_core::Role::User)
        .expect("stored user message");
    assert_eq!(
        stored_user.attachments[0].mime_type,
        shale_core::PDF_MIME_TYPE
    );
    assert_eq!(
        stored_user.attachments[0].data_base64,
        Some(shale_core::encode_base64(&opaque_bytes))
    );

    let partial_text = user_message_text(&bodies[1]);
    let expected = "[About 9 characters are missing: this PDF uses embedded font \
         encodings Shale can't decode]\n\nReadable caption text";
    assert!(
        partial_text.contains(expected),
        "missing note/text in partial request: {partial_text}"
    );
    assert!(!partial_text.contains("%PDF-"));
    assert!(!partial_text.contains("Quarterly"));
}

#[tokio::test]
async fn note_about_missing_text_survives_the_size_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("long.pdf");
    let limit = shale_providers::MAX_INLINE_TEXT_BYTES;
    let pdf_bytes = write_pdf(
        &path,
        &"Quarterly".repeat(limit / 90),
        &"readable ".repeat(limit / 8),
    );
    let (addr, captured) = spawn_fallback_server().await;
    let (engine, mut rx, _store) = spawn_engine();
    let provider = save_fallback_provider(&engine, &mut rx, format!("http://{addr}/v1")).await;

    let attachment = attach_pdf(&engine, &mut rx, &path).await;
    assert_eq!(attachment.mime_type, shale_core::PDF_MIME_TYPE);
    assert!(attachment.size_bytes > limit as u64);
    assert_eq!(
        attachment.data_base64,
        Some(shale_core::encode_base64(&pdf_bytes))
    );

    let (_, warnings) = send_pdf_turn(&engine, &mut rx, &provider, attachment).await;
    assert!(
        !warnings
            .iter()
            .any(|(title, _)| title == "PDF Text Extraction Failed"),
        "unexpected extraction failure warning: {warnings:?}"
    );

    // Requests keep only the first `limit` bytes, so the missing-text note must appear at the start.
    let bodies = captured.lock().await;
    assert_eq!(bodies.len(), 1);
    let text = user_message_text(&bodies[0]);
    let marker = "[Attachment: long.pdf]\n```\n";
    let start = text
        .find(marker)
        .map(|idx| idx + marker.len())
        .unwrap_or_else(|| {
            panic!(
                "missing attachment marker in request text: {}",
                &text[..text.len().min(300)]
            )
        });
    assert!(
        text[start..].starts_with("[About 52"),
        "expected missing-text note at start of extracted text, got: {:?}",
        &text[start..text.len().min(start + 120)]
    );
    assert!(!text.contains("%PDF-"));
}

#[tokio::test]
async fn indexing_a_folder_warns_about_unreadable_pdfs() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_pdf(&dir.path().join("opaque.pdf"), "Quarterly revenue", "p. 1");
    let (engine, mut rx, _store) = spawn_engine();

    engine
        .send(AppCommand::AddKnowledgeFolder {
            path: dir.path().to_string_lossy().into_owned(),
        })
        .expect("send");
    let message = recv_until(&mut rx, |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Some PDF Text Not Indexed" => Some(message),
        _ => None,
    })
    .await;
    assert!(message.starts_with("1 PDF could not"), "{message}");
}
