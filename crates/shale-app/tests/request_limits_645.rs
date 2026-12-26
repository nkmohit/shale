//! A conversation whose images outgrow the request limit of its provider keeps working (#645).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, Conversation, CoreEvent, Message,
    ModelParams, ProviderConfig, ProviderKind, SecretKey, SecretStore as _,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const IMAGE_COUNT: usize = 11;

/// Reads one HTTP request, answers with `sse`, and returns the request body.
async fn answer_request(mut socket: TcpStream, sse: &str) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = vec![0_u8; 256 * 1024];
    let mut body_range = None;
    loop {
        let read = socket.read(&mut chunk).await.expect("read request");
        assert!(
            read > 0,
            "connection closed before the request was complete"
        );
        request.extend_from_slice(&chunk[..read]);
        if body_range.is_none()
            && let Some(headers_len) = request.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let headers = String::from_utf8_lossy(&request[..headers_len]).to_lowercase();
            let content_length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .expect("content-length header");
            body_range = Some(headers_len + 4..headers_len + 4 + content_length);
        }
        if let Some(range) = &body_range
            && request.len() >= range.end
        {
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            return request[range.clone()].to_vec();
        }
    }
}

/// A PNG with 3 bytes per pixel.
fn noise_png(width: u32, height: u32) -> Vec<u8> {
    let mut seed = 1_u32;
    let noise = image::RgbImage::from_fn(width, height, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [_, r, g, b] = seed.to_le_bytes();
        image::Rgb([r, g, b])
    });
    let mut png = Vec::new();
    noise
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode png");
    png
}

async fn continue_image_heavy_conversation(kind: ProviderKind, sse: &str) {
    // About 3 MB, which is below every limit for a single image.
    let png = noise_png(1_100, 900);
    // The oldest image is as large, but wider than Claude allows, so it is also made smaller.
    let wide_png = noise_png(9_000, 110);
    assert!(png.len() * IMAGE_COUNT > 30 * 1024 * 1024);
    let data = shale_core::encode_base64(&png);

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let conversation = Conversation::new("Screenshots");
    store
        .create_conversation(&conversation)
        .expect("conversation");
    let mut stored = Vec::new();
    let mut parent = None;
    for index in 0..IMAGE_COUNT {
        let png = if index == 0 { &wide_png } else { &png };
        let mut message = Message::user(conversation.id, parent, "Look at this.");
        message.attachments = vec![Attachment {
            id: AttachmentId::new(),
            name: format!("shot-{index}.png"),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: png.len() as u64,
            path: None,
            data_base64: Some(shale_core::encode_base64(png)),
            blob_sha256: None,
        }];
        store.insert_message(&message).expect("message");
        parent = Some(message.id);
        stored.push(message);
    }
    store
        .set_active_leaf(conversation.id, parent)
        .expect("leaf");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let mut provider = ProviderConfig::for_kind(kind);
    let version = if kind == ProviderKind::Google {
        "v1beta"
    } else {
        "v1"
    };
    provider.base_url = format!("http://{}/{version}", listener.local_addr().expect("addr"));
    provider.enabled = true;
    secrets
        .set(&provider.keychain_account, &SecretKey::new("test-key"))
        .expect("secret");
    store.upsert_provider_config(&provider).expect("provider");
    let max_body_bytes = shale_core::request_limits(kind, &provider.base_url, None)
        .max_body_bytes
        .expect("documented limit");

    let (engine, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );

    let mut notices = Vec::new();
    for turn in 0..2 {
        engine
            .send(AppCommand::SendMessage {
                preset_id: shale_core::ActivePreset::None,
                conversation_id: conversation.id,
                parent_id: None,
                content: format!("Question {turn}"),
                attachments: Vec::new(),
                provider_id: Some(provider.id),
                provider: kind,
                model_id: "test-model".into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .expect("send");
        // Provider clients also ask for the model list, on connections of their own.
        let serve = async {
            loop {
                let (socket, _) = listener.accept().await.expect("accept");
                let mut start = [0_u8; 4];
                let peeked = socket.peek(&mut start).await.expect("peek");
                if start[..peeked].starts_with(b"POST") {
                    break answer_request(socket, sse).await;
                }
            }
        };
        let finish = async {
            loop {
                match events.recv().await.expect("engine event") {
                    CoreEvent::Notification { title, message, .. }
                        if title == "Older Images Not Sent" =>
                    {
                        notices.push(message);
                    }
                    CoreEvent::Notification { title, message, .. }
                        if title.ends_with("Made Smaller") =>
                    {
                        panic!("an image that is not sent is reported twice: {message}");
                    }
                    CoreEvent::StreamError { error, .. } => panic!("stream failed: {error}"),
                    CoreEvent::StreamFinished { .. } => break,
                    _ => {}
                }
            }
        };
        let (body, ()) = tokio::time::timeout(Duration::from_secs(90), async {
            tokio::join!(serve, finish)
        })
        .await
        .expect("turn completes");

        assert!(
            body.len() <= max_body_bytes,
            "{} bytes are over the limit of {max_body_bytes}",
            body.len()
        );
        let body = String::from_utf8(body).expect("JSON is UTF-8");
        let kept = body.matches(data.as_str()).count();
        assert!(kept > 0, "images that fit are still sent");
        for index in 0..IMAGE_COUNT {
            assert_eq!(
                body.contains(&format!("[image omitted: shot-{index}.png]")),
                index < IMAGE_COUNT - kept,
                "the oldest images are left out, and the model is told: {index}"
            );
        }
    }

    assert_eq!(
        notices.len(),
        1,
        "told once, not on every turn: {notices:?}"
    );
    assert!(notices[0].contains("shot-0.png"), "{notices:?}");
    let mut tree = store.load_tree(conversation.id).expect("tree");
    store.hydrate_tree(&mut tree).expect("hydrate tree");
    for message in &stored {
        let saved = tree.get(message.id).expect("message");
        assert_eq!(saved.content, message.content);
        assert!(
            saved.attachments == message.attachments,
            "stored images change"
        );
    }
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn anthropic_requests_stay_within_the_limit() {
    continue_image_heavy_conversation(
        ProviderKind::Anthropic,
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn gemini_requests_stay_within_the_limit() {
    continue_image_heavy_conversation(
        ProviderKind::Google,
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
    )
    .await;
}
