use std::sync::Mutex;

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, CostSummary, Message,
    Role,
};

use super::helpers::*;
use super::*;

fn send(conversation_id: ConversationId, model_id: &str) -> AppCommand {
    AppCommand::SendMessage {
        preset_id: shale_core::ActivePreset::None,
        conversation_id,
        parent_id: None,
        content: "a paper boat on a quiet lake at sunset".into(),
        attachments: Vec::new(),
        provider_id: None,
        provider: ProviderKind::OpenAiCompatible,
        model_id: model_id.into(),
        params: ModelParams::default(),
        use_knowledge: false,
    }
}

/// Waits for the turn to finish and returns the images announced on the way.
async fn finish_turn(rx: &mut CoreEventReceiver) -> Vec<Attachment> {
    let mut images = Vec::new();
    recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::MessageAttachmentAdded { attachment, .. } => {
            images.push(*attachment);
            None
        }
        CoreEvent::StreamFinished { status, .. } => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("image turn failed: {error}"),
        _ => None,
    })
    .await;
    images
}

async fn next_cost_summary(rx: &mut CoreEventReceiver) -> CostSummary {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn generated_images_are_stored_priced_shown_in_arena_and_saved() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(400.0, 5, 8))
        .await
        .expect("spawn mock server");
    let export_dir = tempfile::tempdir().expect("export dir");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        EngineConfig {
            export_dir_override: Some(export_dir.path().to_path_buf()),
            ..test_engine_config()
        },
    );
    wait_bootstrap(&mut rx).await;
    // Another spelling of 127.0.0.1. It is not plainly local, so it counts as hosted. Only a hosted
    // API is priced by model name: a server on this computer has no known price until the user
    // sets one.
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1().replace("127.0.0.1", "2130706433"),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    // A hosted card of this kind only gets requests that name it (#859).
    let provider_id = store
        .list_provider_configs()
        .unwrap()
        .into_iter()
        .find(|card| card.base_url.contains("2130706433"))
        .map(|card| card.id);
    assert!(provider_id.is_some());
    let send = |conversation_id, model| {
        let mut command = send(conversation_id, model);
        if let AppCommand::SendMessage {
            provider_id: card, ..
        } = &mut command
        {
            *card = provider_id;
        }
        command
    };

    // Inline base64 reply, billed by the reported tokens.
    let conversation_id = ConversationId::new();
    handle.send(send(conversation_id, "gpt-image-1")).unwrap();
    let images = finish_turn(&mut rx).await;
    assert_eq!(images.len(), 1);
    let summary = next_cost_summary(&mut rx).await;
    assert!((summary.total_cost_usd - 0.045).abs() < 1e-9, "{summary:?}");

    // URL reply without usage, billed per image.
    handle.send(send(conversation_id, "dall-e-3")).unwrap();
    assert_eq!(finish_turn(&mut rx).await.len(), 1);
    let summary = next_cost_summary(&mut rx).await;
    assert!((summary.total_cost_usd - 0.085).abs() < 1e-9, "{summary:?}");
    assert_eq!(summary.unpriced_requests, 0);

    // The images are on the stored assistant messages, and SQL agrees on the price.
    let tree = store.load_tree(conversation_id).unwrap();
    let replies: Vec<&Message> = tree
        .all_messages()
        .filter(|m| m.role == Role::Assistant)
        .collect();
    assert_eq!(replies.len(), 2);
    assert!(replies.iter().all(|m| m.generated_image_count() == 1));
    let stored = store.compute_cost_summary().unwrap();
    assert!((stored.total_cost_usd - 0.085).abs() < 1e-9, "{stored:?}");

    // Arena columns hold the image and its price.
    handle
        .send(AppCommand::RunArena {
            window_id: WindowId::new(),
            prompt: "a paper boat".into(),
            targets: vec![ArenaTarget {
                provider_id,
                ..ArenaTarget::new(
                    ProviderKind::OpenAiCompatible,
                    "dall-e-3",
                    ModelParams::default(),
                )
            }],
        })
        .unwrap();
    let mut arena_images = 0;
    let session_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ArenaAttachmentAdded { .. } => {
            arena_images += 1;
            None
        }
        CoreEvent::ArenaColumnFinished {
            session_id,
            cost_usd,
            status,
            ..
        } => {
            assert_eq!(status, MessageStatus::Complete);
            assert_eq!(cost_usd, Some(0.04));
            Some(session_id)
        }
        _ => None,
    })
    .await;
    assert_eq!(arena_images, 1);
    let session = store.load_arena_session(session_id).unwrap();
    assert_eq!(session.columns[0].generated_image_count(), 1);

    // Saving writes the image bytes under a name whose extension matches its type, and a
    // second image with the same name does not replace the first.
    let first = images[0].clone();
    let first_bytes = shale_core::decode_base64(first.data_base64.as_deref().unwrap()).unwrap();
    let mut second = first.clone();
    second.id = shale_core::AttachmentId::new();
    second.data_base64 = Some("AAAA".into());
    for mut image in [first, second] {
        image.name = "../boat.command".into();
        handle
            .send(AppCommand::SaveImage {
                attachment: Box::new(image),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title.starts_with("Image Save") => {
                assert_eq!(title, "Image Saved", "{message}");
                Some(())
            }
            _ => None,
        })
        .await;
    }
    let read = |name: &str| std::fs::read(export_dir.path().join(name)).expect(name);
    assert_eq!(read("boat.png"), first_bytes);
    assert_eq!(read("boat (2).png"), [0, 0, 0]);

    // Deleting the conversation keeps its image cost in the total: the money was spent, and
    // deleting chats must not reset a budget (#776).
    let spent = store.compute_cost_summary().unwrap();
    assert!((spent.total_cost_usd - 0.125).abs() < 1e-9, "{spent:?}");
    handle
        .send(AppCommand::DeleteConversation { conversation_id })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationDeleted {
            conversation_id: deleted,
        } if deleted == conversation_id => Some(()),
        _ => None,
    })
    .await;
    assert!(store.load_tree(conversation_id).is_err());
    assert_eq!(store.compute_cost_summary().unwrap(), spent);

    // Titles and Quick Ask never send their prompts to an image model: the only
    // requests were the two chat turns and the Arena column.
    handle
        .send(AppCommand::RunQuickAsk {
            window_id: shale_core::WindowId::new(),
            request_id: 7,
            prompt: "hello".into(),
            provider_id,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "dall-e-3".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskError { request_id: 7, .. } => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(mock.requests_served(), 3);

    handle.shutdown();
    mock.shutdown().await;
}

/// A picture server that records the body of every request and answers only once `true` is
/// sent on the returned gate. It speaks both the OpenAI and the Gemini format.
async fn spawn_gated_picture_server() -> (
    String,
    Arc<Mutex<Vec<serde_json::Value>>>,
    tokio::sync::watch::Sender<bool>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind picture server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local_addr"));
    let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut gate = gate_rx.clone();
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let (head, body) = loop {
                    match socket.read(&mut tmp).await {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                    // The JSON body is complete once it parses.
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        && let Ok(json) =
                            serde_json::from_slice::<serde_json::Value>(&buf[pos + 4..])
                    {
                        break (String::from_utf8_lossy(&buf[..pos]).into_owned(), json);
                    }
                };
                let is_picture =
                    head.contains("/images/generations") || head.contains("-image:stream");
                if !is_picture {
                    // Requests for a title and the like are not what these tests count.
                    let _ = socket
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                seen.lock().unwrap().push(body);
                if gate.wait_for(|open| *open).await.is_err() {
                    return;
                }
                let png = shale_bench::mock_server::MOCK_IMAGE_PNG_BASE64;
                let (content_type, reply) = if head.contains("/images/generations") {
                    let reply = serde_json::json!({
                        "data": [{ "b64_json": png }],
                        "usage": { "input_tokens": 10, "output_tokens": 1_000 },
                    });
                    ("application/json", reply.to_string())
                } else {
                    let event = serde_json::json!({
                        "candidates": [{
                            "content": { "parts": [
                                { "inlineData": { "mimeType": "image/png", "data": png } },
                            ] },
                            "finishReason": "STOP",
                        }],
                        "usageMetadata": { "promptTokenCount": 10, "candidatesTokenCount": 1_120 },
                    });
                    ("text/event-stream", format!("data: {event}\n\n"))
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    reply.len()
                );
                let _ = socket.write_all((head + &reply).as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base_url, requests, gate_tx)
}

/// Waits until the server has received `count` picture requests.
async fn wait_for_requests(requests: &Mutex<Vec<serde_json::Value>>, count: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while requests.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the picture request should arrive");
}

#[tokio::test]
async fn regenerating_twice_orders_one_picture() {
    let (base_url, requests, gate) = spawn_gated_picture_server().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;

    gate.send_replace(true);
    let conversation_id = ConversationId::new();
    handle.send(send(conversation_id, "gpt-image-2")).unwrap();
    assert_eq!(finish_turn(&mut rx).await.len(), 1);
    let first_reply = store
        .load_tree(conversation_id)
        .unwrap()
        .all_messages()
        .find(|m| m.role == Role::Assistant)
        .expect("reply")
        .clone();
    assert_eq!(
        first_reply.latency.expect("latency").tokens_per_sec,
        0.0,
        "a picture has no speed"
    );

    // Every window sends its commands through a sender of the one engine.
    gate.send_replace(false);
    let regenerate = || AppCommand::Regenerate {
        preset_id: shale_core::ActivePreset::None,
        conversation_id,
        assistant_message_id: first_reply.id,
        provider_id: None,
        provider: ProviderKind::OpenAiCompatible,
        model_id: "gpt-image-2".into(),
        params: ModelParams::default(),
        use_knowledge: false,
    };
    let second_window = handle.command_sender();
    handle.send(regenerate()).unwrap();
    handle.send(regenerate()).unwrap();
    second_window.send(regenerate()).unwrap();
    for _ in 0..2 {
        recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::Notification { title, .. } if title == "Image in Progress" => Some(()),
            CoreEvent::StreamFinished { status, .. } => panic!("picture was given up: {status:?}"),
            _ => None,
        })
        .await;
    }
    wait_for_requests(&requests, 2).await;
    gate.send_replace(true);
    assert_eq!(finish_turn(&mut rx).await.len(), 1);
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "the first picture and one more"
    );

    // Once it is done, the user can ask for another one.
    handle.send(regenerate()).unwrap();
    assert_eq!(finish_turn(&mut rx).await.len(), 1);
    assert_eq!(requests.lock().unwrap().len(), 3);
    handle.shutdown();
}

#[tokio::test]
async fn a_gemini_picture_request_holds_the_prompt_and_nothing_else_from_the_chat() {
    let (base_url, requests, gate) = spawn_gated_picture_server().await;
    gate.send_replace(true);
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    let picture = |name: &str| Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 70,
        path: None,
        data_base64: Some(shale_bench::mock_server::MOCK_IMAGE_PNG_BASE64.into()),
        blob_sha256: None,
    };
    // A chat with a local model, with a picture in it.
    let conversation = Conversation::new("Private");
    let conversation_id = conversation.id;
    store.create_conversation(&conversation).unwrap();
    let mut question = Message::user(conversation_id, None, "PRIVATE question");
    question.attachments.push(picture("private.png"));
    store.insert_message(&question).unwrap();
    let answer = Message::assistant(
        conversation_id,
        Some(question.id),
        ProviderKind::Ollama,
        "llama3.3",
        "PRIVATE answer",
        MessageStatus::Complete,
    );
    store.insert_message(&answer).unwrap();
    store
        .set_active_leaf(conversation_id, Some(answer.id))
        .unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Google);
    cfg.base_url = base_url.clone();
    cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig {
            config: cfg.clone(),
        })
        .unwrap();
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::Google,
            account: cfg.keychain_account.clone(),
            api_key: SecretKey::new("test-key"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            providers,
            configured_keys,
            ..
        } if configured_keys.contains(&ProviderKind::Google)
            && providers.iter().any(|p| p.base_url == base_url) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let ask = |attachments| AppCommand::SendMessage {
        preset_id: shale_core::ActivePreset::None,
        conversation_id,
        parent_id: None,
        content: "a red kite".into(),
        attachments,
        provider_id: None,
        provider: ProviderKind::Google,
        model_id: "gemini-3.1-flash-image".into(),
        params: ModelParams {
            system_prompt: Some("PRIVATE instructions".into()),
            ..ModelParams::default()
        },
        use_knowledge: false,
    };
    handle.send(ask(Vec::new())).unwrap();
    assert_eq!(finish_turn(&mut rx).await.len(), 1);
    handle.send(ask(vec![picture("mine.png")])).unwrap();
    assert_eq!(finish_turn(&mut rx).await.len(), 1);

    let bodies = requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0]["contents"],
        serde_json::json!([{ "role": "user", "parts": [{ "text": "a red kite" }] }])
    );
    let parts = bodies[1]["contents"][0]["parts"].as_array().expect("parts");
    assert_eq!(bodies[1]["contents"].as_array().map(Vec::len), Some(1));
    assert_eq!(parts.len(), 2, "the prompt and its own picture: {parts:?}");
    assert!(parts[1].get("inlineData").is_some());
    for body in &bodies {
        assert!(body.get("systemInstruction").is_none(), "{body}");
        assert!(!body.to_string().contains("PRIVATE"), "{body}");
    }
    handle.shutdown();
}

#[tokio::test]
async fn local_only_image_generation_refuses_cross_origin_urls_and_allows_same_origin() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};

    let png = shale_core::decode_base64(shale_bench::mock_server::MOCK_IMAGE_PNG_BASE64)
        .expect("decode mock png");

    let other_hits = Arc::new(AtomicUsize::new(0));
    let other_counter = Arc::clone(&other_hits);
    let other_png = png.clone();
    let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind other server");
    let other_url = format!(
        "http://{}",
        other_listener.local_addr().expect("other addr")
    );
    let other_app = Router::new().route(
        "/track.png",
        get(move || {
            other_counter.fetch_add(1, Ordering::SeqCst);
            let body = other_png.clone();
            async move { body }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(other_listener, other_app).await;
    });

    let primary_other_url = other_url.clone();
    let primary_png = png.clone();
    let primary_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind primary server");
    let primary_base_url = format!(
        "http://{}/v1",
        primary_listener.local_addr().expect("primary addr")
    );
    let primary_app = Router::new()
        .route(
            "/v1/images/generations",
            post(
                move |headers: HeaderMap, axum::Json(body): axum::Json<serde_json::Value>| {
                    let other_url = primary_other_url.clone();
                    async move {
                        let prompt = body["prompt"].as_str().unwrap_or_default();
                        let url = if prompt.contains("external") {
                            "https://external.example/track.png".to_owned()
                        } else if prompt.contains("other-local") {
                            format!("{other_url}/track.png")
                        } else {
                            let host = headers["host"].to_str().unwrap().to_owned();
                            format!("http://{host}/files/pic.png")
                        };
                        axum::Json(serde_json::json!({ "data": [{ "url": url }] }))
                    }
                },
            ),
        )
        .route(
            "/files/pic.png",
            get(move || {
                let body = primary_png.clone();
                async move { body }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(primary_listener, primary_app).await;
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
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        primary_base_url,
        ProviderKind::OpenAiCompatible,
    )
    .await;

    let conversation_id = ConversationId::new();

    // 1. Explicit `local_only: true` refuses an external HTTPS URL without leaving localhost.
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::None,
            conversation_id,
            parent_id: None,
            content: "draw external tracker".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "dall-e-3".into(),
            params: ModelParams {
                local_only: true,
                ..ModelParams::default()
            },
            use_knowledge: false,
        })
        .unwrap();
    let err = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamError { error, .. } => Some(error),
        CoreEvent::StreamFinished { status, .. } => {
            panic!("external image URL unexpectedly succeeded: {status:?}")
        }
        _ => None,
    })
    .await;
    assert!(err.contains("local-only"), "{err}");

    // 2. Local Private preset enforces `local_only` even when `params.local_only` starts false.
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::Id(shale_core::LOCAL_PRIVATE_PRESET_ID),
            conversation_id,
            parent_id: None,
            content: "draw other-local tracker".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "dall-e-3".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let err = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamError { error, .. } => Some(error),
        CoreEvent::StreamFinished { status, .. } => {
            panic!("cross-origin image URL unexpectedly succeeded: {status:?}")
        }
        _ => None,
    })
    .await;
    assert!(err.contains("local-only"), "{err}");

    // 3. Same-origin image URL from the configured local endpoint still succeeds.
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::Id(shale_core::LOCAL_PRIVATE_PRESET_ID),
            conversation_id,
            parent_id: None,
            content: "draw same-origin boat".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "dall-e-3".into(),
            params: ModelParams {
                local_only: true,
                ..ModelParams::default()
            },
            use_knowledge: false,
        })
        .unwrap();
    let imgs = finish_turn(&mut rx).await;
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].mime_type, "image/png");
    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        0,
        "non-provider origin must never receive a request under local_only"
    );

    handle.shutdown();
}
