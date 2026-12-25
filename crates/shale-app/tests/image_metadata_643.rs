//! Regression test for photo metadata reaching providers and the database (#643).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, Conversation, CoreEvent, Message,
    ModelParams, ProviderConfig, ProviderKind, SecretKey, SecretStore as _,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Accepts one HTTP request, answers with a minimal Anthropic stream, and returns the body.
async fn capture_one_request(listener: &tokio::net::TcpListener) -> serde_json::Value {
    let (mut socket, _) = listener.accept().await.expect("accept");
    let mut request = Vec::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    let body = loop {
        let read = socket.read(&mut chunk).await.expect("read request");
        assert!(read > 0, "connection closed before the request ended");
        request.extend_from_slice(&chunk[..read]);
        let Some(headers_len) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let content_length: usize = String::from_utf8_lossy(&request[..headers_len])
            .to_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
            .expect("content-length header");
        if let Some(body) = request.get(headers_len + 4..headers_len + 4 + content_length) {
            break serde_json::from_slice(body).expect("json body");
        }
    };
    let sse = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    socket
        .write_all(response.as_bytes())
        .await
        .expect("write response");
    body
}

/// A 40x20 JPEG whose EXIF block has orientation 6 (rotate 90 degrees) and a GPS IFD.
fn phone_photo() -> Vec<u8> {
    let mut jpeg = Vec::new();
    image::RgbImage::new(40, 20)
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .expect("encode jpeg");
    let mut exif = b"Exif\0\0MM\0\x2A\0\0\0\x08\0\x02".to_vec();
    exif.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]);
    exif.extend_from_slice(&[0x88, 0x25, 0, 4, 0, 0, 0, 1, 0, 0, 0, 38]);
    exif.extend_from_slice(&[0; 4]);
    // GPS IFD with one entry: GPSLatitudeRef = "N".
    exif.extend_from_slice(&[0, 1, 0, 1, 0, 2, 0, 0, 0, 2, b'N', 0, 0, 0, 0, 0, 0, 0]);
    let mut segment = vec![0xFF, 0xE1];
    segment.extend_from_slice(&(exif.len() as u16 + 2).to_be_bytes());
    segment.extend_from_slice(&exif);
    jpeg.splice(2..2, segment);
    jpeg
}

fn assert_clean_and_upright(data_base64: &str) {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .expect("valid base64");
    assert!(!bytes.windows(6).any(|w| w == b"Exif\0\0"), "EXIF is left");
    let image = image::load_from_memory(&bytes).expect("decodable");
    assert_eq!((image.width(), image.height()), (20, 40));
}

/// Waits for one turn to end. Returns the request that was sent and the warnings about images.
async fn finish_turn(
    listener: &tokio::net::TcpListener,
    events: &mut CoreEventReceiver,
) -> (serde_json::Value, Vec<String>) {
    let wait_for_finish = async {
        let mut warnings = Vec::new();
        loop {
            match events.recv().await.expect("engine event") {
                CoreEvent::Notification { title, message, .. } if title == "Image Not Sent" => {
                    warnings.push(message);
                }
                CoreEvent::StreamError { error, .. } => panic!("stream failed: {error}"),
                CoreEvent::StreamFinished { .. } => break warnings,
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(capture_one_request(listener), wait_for_finish)
    })
    .await
    .expect("turn completes")
}

/// The base64 data of every image in an Anthropic request.
fn sent_images(body: &serde_json::Value) -> Vec<&str> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|block| block["source"]["data"].as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn photo_metadata_is_neither_sent_nor_stored() {
    let photo = phone_photo();
    // A HEIC under a wrong name: its metadata cannot be located, so it must not be sent.
    let renamed_heic = |name: &str| Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: "image/jpeg".into(),
        kind: AttachmentKind::Image,
        size_bytes: 12,
        path: None,
        data_base64: Some(shale_core::encode_base64(b"\0\0\0\x18ftypheic")),
        blob_sha256: None,
    };
    let raw_attachment = || Attachment {
        id: AttachmentId::new(),
        name: "pasted.jpg".into(),
        mime_type: "image/jpeg".into(),
        kind: AttachmentKind::Image,
        size_bytes: photo.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(&photo)),
        blob_sha256: None,
    };

    // A message stored by an older version, with the metadata still in place.
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let conversation = Conversation::new("Holiday");
    store
        .create_conversation(&conversation)
        .expect("conversation");
    let mut old_message = Message::user(conversation.id, None, "Where is this?");
    old_message.attachments = vec![raw_attachment(), renamed_heic("old.jpg")];
    store.insert_message(&old_message).expect("message");
    store
        .set_active_leaf(conversation.id, Some(old_message.id))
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

    // One photo is attached from disk, the other is pasted and reaches the engine as is.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("photo.jpg");
    std::fs::write(&path, &photo).expect("write photo");
    engine
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id: shale_core::WindowId::new(),
                conversation_id: None,
            },
            paths: vec![path.to_string_lossy().into_owned()],
        })
        .expect("attach");
    let attached = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let CoreEvent::ContextAttachmentReady { attachment, .. } =
                events.recv().await.expect("engine event")
            {
                break attachment;
            }
        }
    })
    .await
    .expect("photo is attached");
    assert_clean_and_upright(attached.data_base64.as_deref().expect("data"));

    engine
        .send(AppCommand::SendMessage {
            conversation_id: conversation.id,
            parent_id: Some(old_message.id),
            content: "And these?".into(),
            attachments: vec![attached, raw_attachment(), renamed_heic("new.jpg")],
            provider_id: Some(provider.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-5".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send");
    let (body, warnings) = finish_turn(&listener, &mut events).await;
    assert_eq!(
        warnings.len(),
        2,
        "one for the new message, one for the old"
    );
    assert!(
        warnings[0].contains("`new.jpg` was not sent"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("`old.jpg` was not sent"),
        "{warnings:?}"
    );
    assert_eq!(
        sent_images(&body).len(),
        3,
        "the old photo and both new ones"
    );
    for note in [
        "[Image `old.jpg` was not sent",
        "[Image `new.jpg` was not sent",
    ] {
        assert!(body.to_string().contains(note), "{note}");
    }

    for data in sent_images(&body) {
        assert_clean_and_upright(data);
    }

    let mut tree = store.load_tree(conversation.id).expect("tree");
    store.hydrate_tree(&mut tree).expect("hydrate tree");
    let new_message = tree
        .all_messages()
        .find(|message| message.content.starts_with("And these?"))
        .expect("stored message");
    assert!(
        new_message
            .content
            .contains("[Image `new.jpg` was not sent")
    );
    assert_eq!(new_message.attachments.len(), 2);
    for attachment in &new_message.attachments {
        assert_clean_and_upright(attachment.data_base64.as_deref().expect("data"));
    }

    // Lazy blob-backed trees stay lightweight in the cache (no base64 pinned in memory),
    // and the stored message and image that cannot be cleaned are unchanged.
    engine
        .send(AppCommand::SelectConversation {
            conversation_id: conversation.id,
        })
        .expect("select");
    let cached_tree = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let CoreEvent::ConversationLoaded { tree } =
                events.recv().await.expect("engine event")
            {
                break tree;
            }
        }
    })
    .await
    .expect("conversation is loaded");
    let cached = cached_tree.get(old_message.id).expect("old message");
    assert_eq!(cached.content, old_message.content);
    assert_eq!(cached.attachments.len(), 2);
    assert!(
        cached
            .attachments
            .iter()
            .all(|att| att.data_base64.is_none() && att.blob_sha256.is_some()),
        "cached blob-backed attachments stay lazy"
    );
    assert_eq!(
        tree.get(old_message.id).expect("old message").attachments,
        old_message.attachments
    );

    // An edit resends the attachments of the old message, and stores them again.
    engine
        .send(AppCommand::EditAndBranch {
            conversation_id: conversation.id,
            target_message_id: old_message.id,
            new_content: "Which town?".into(),
            attachments: old_message.attachments.clone(),
            provider_id: Some(provider.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-5".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("edit");
    let (body, warnings) = finish_turn(&listener, &mut events).await;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(sent_images(&body).len(), 1);
    let mut tree = store.load_tree(conversation.id).expect("tree");
    store.hydrate_tree(&mut tree).expect("hydrate tree");
    let edited = tree
        .all_messages()
        .find(|message| message.content.starts_with("Which town?"))
        .expect("stored edit");
    assert!(edited.content.contains("[Image `old.jpg` was not sent"));
    assert_eq!(edited.attachments.len(), 1);
    assert_clean_and_upright(edited.attachments[0].data_base64.as_deref().expect("data"));
    engine.shutdown();
}
