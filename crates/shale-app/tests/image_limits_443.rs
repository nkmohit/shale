//! Regression test for conversations blocked by an image Anthropic rejects (#443, #552).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, Conversation, CoreEvent, Message,
    ModelParams, ProviderConfig, ProviderKind, SecretKey, SecretStore as _,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Accepts one HTTP request, answers with a minimal Anthropic stream, and returns the body.
async fn capture_one_request(listener: tokio::net::TcpListener) -> serde_json::Value {
    let (mut socket, _) = listener.accept().await.expect("accept");
    let mut request = Vec::new();
    let mut chunk = vec![0_u8; 64 * 1024];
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
            break;
        }
    }
    let sse = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    socket
        .write_all(response.as_bytes())
        .await
        .expect("write response");
    serde_json::from_slice(&request[body_range.expect("body")]).expect("json body")
}

fn image(name: &str, mime_type: &str, bytes: &[u8]) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: mime_type.into(),
        kind: AttachmentKind::Image,
        size_bytes: bytes.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(bytes)),
        blob_sha256: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn follow_up_succeeds_in_a_conversation_with_rejected_images() {
    let limits = shale_providers::image_limits(ProviderKind::Anthropic);

    let mut seed = 1_u32;
    let noise = image::RgbImage::from_fn(1_700, 1_500, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [_, r, g, b] = seed.to_le_bytes();
        image::Rgb([r, g, b])
    });
    let mut oversized_png = Vec::new();
    noise
        .write_to(
            &mut std::io::Cursor::new(&mut oversized_png),
            image::ImageFormat::Png,
        )
        .expect("encode png");
    assert!(oversized_png.len() > limits.max_bytes);
    let mut corrupt_png = b"\x89PNG\r\n\x1a\n".to_vec();
    corrupt_png.resize(limits.max_bytes + 1, 0);
    let picture = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| {
        image::Rgb([(x * 4) as u8, (y * 4) as u8, (x ^ y) as u8])
    }));
    let encoded = |format| {
        let mut bytes = Vec::new();
        picture
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode image");
        bytes
    };
    let webp = encoded(image::ImageFormat::WebP);
    let small_png = encoded(image::ImageFormat::Png);
    let wide_png = |width| {
        let mut bytes = Vec::new();
        image::DynamicImage::new_rgb8(width, 4)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode image");
        bytes
    };
    let small_jpeg = encoded(image::ImageFormat::Jpeg);
    let mut not_base64 = image("edited.png", "image/png", &small_png);
    not_base64.data_base64 = Some("iVBORw0KGgo*".into());
    let mut without_data = image("imported.png", "image/png", b"");
    without_data.data_base64 = None;
    let left_out = [
        "corrupt.png",
        "iphone.jpg",
        "cut.png",
        "cut.jpg",
        "edited.png",
        "imported.png",
    ];

    // A conversation stored by an older build: nothing was checked at attach time.
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let conversation = Conversation::new("Stuck");
    store
        .create_conversation(&conversation)
        .expect("conversation");
    let mut stuck = Message::user(conversation.id, None, "What is this?");
    stuck.attachments = vec![
        image("retina.png", "image/png", &oversized_png),
        image("corrupt.png", "image/png", &corrupt_png),
        image("photo.jpg", "image/jpeg", &webp),
        // A HEIC renamed to `.jpg`: under every limit, but no provider accepts it.
        image("iphone.jpg", "image/jpeg", b"\0\0\0\x18ftypheic"),
        // Cut-off downloads that are far below every limit.
        image("cut.png", "image/png", &small_png[..small_png.len() / 2]),
        image("cut.jpg", "image/jpeg", &small_jpeg[..small_jpeg.len() / 2]),
        not_base64,
        without_data,
        // Few bytes, but wider than the limit.
        image("stored.png", "image/png", &wide_png(8_100)),
    ];
    store.insert_message(&stuck).expect("message");
    store
        .set_active_leaf(conversation.id, Some(stuck.id))
        .expect("leaf");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let mut provider = ProviderConfig::for_kind(ProviderKind::Anthropic);
    provider.base_url = format!("http://{}/v1", listener.local_addr().expect("addr"));
    provider.enabled = true;
    secrets
        .set(&provider.keychain_account, &SecretKey::new("sk-ant-test"))
        .expect("secret");
    store.upsert_provider_config(&provider).expect("provider");

    let (engine, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    engine
        .send(AppCommand::SendMessage {
            conversation_id: conversation.id,
            parent_id: Some(stuck.id),
            content: "Still there?".into(),
            attachments: vec![image("pasted.png", "image/png", &wide_png(8_200))],
            provider_id: Some(provider.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-5".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send");

    let wait_for_result = async {
        let mut warning = None;
        let mut smaller = Vec::new();
        loop {
            match events.recv().await.expect("engine event") {
                CoreEvent::Notification { title, message, .. } if title == "Image Not Sent" => {
                    warning = Some(message);
                }
                CoreEvent::Notification { title, message, .. } if title == "Image Made Smaller" => {
                    smaller.push(message);
                }
                CoreEvent::StreamError { error, .. } => panic!("stream failed: {error}"),
                CoreEvent::StreamFinished { .. } => break (warning, smaller),
                _ => {}
            }
        }
    };
    let (body, (warning, smaller)) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(capture_one_request(listener), wait_for_result)
    })
    .await
    .expect("turn completes");

    assert!(
        warning.is_some_and(|message| {
            // The warning names the latest five and counts the rest.
            left_out[1..].iter().all(|name| message.contains(name))
                && message.ends_with("Earlier images that were not sent: 1")
        }),
        "the user is told which images were left out"
    );
    assert_eq!(
        smaller,
        [
            "`pasted.png`, 8200 x 4 to 8000 x 4",
            "`stored.png`, 8100 x 4 to 8000 x 4"
        ],
        "and which were made smaller, each once"
    );
    let blocks: Vec<&serde_json::Value> = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .flat_map(|message| message["content"].as_array().expect("blocks"))
        .collect();
    let images: Vec<_> = blocks.iter().filter(|b| b["type"] == "image").collect();
    let media_types: Vec<_> = images.iter().map(|b| &b["source"]["media_type"]).collect();
    assert_eq!(
        media_types,
        ["image/jpeg", "image/webp", "image/jpeg", "image/jpeg"]
    );
    for block in &images {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(block["source"]["data"].as_str().expect("data"))
            .expect("valid base64");
        // The address is not that of Anthropic, so the lower limit of Amazon Bedrock applies.
        assert!(decoded.len() <= shale_core::MAX_STORED_IMAGE_BYTES);
    }
    for name in left_out {
        let note = format!("[Image `{name}` was not sent");
        assert!(
            blocks
                .iter()
                .any(|b| b["text"].as_str().is_some_and(|text| text.contains(&note))),
            "the model is told that {name} is missing"
        );
    }

    // Only the request is adjusted; the stored message keeps the original images.
    let mut stored = store.load_tree(conversation.id).expect("tree");
    store.hydrate_tree(&mut stored).expect("hydrate tree");
    let stored = stored.get(stuck.id).expect("stuck message");
    assert_eq!(stored.attachments, stuck.attachments);
    engine.shutdown();
}
