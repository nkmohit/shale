use super::helpers::*;
use super::*;

#[tokio::test]
async fn stop_generation_cancels_mid_stream_cleanly() {
    // Slow stream (15 tok/s, 80 tokens -> >5s total) so we deterministically cancel mid-stream
    let mock = spawn_mock_server(MockServerConfig::ephemeral(15.0, 5, 80))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Cancel Test".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Stream a long response that will be cancelled.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    // Wait for first delta, then immediately send StopGeneration
    let msg_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id && !text_delta.is_empty() => Some(message_id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == msg_id => Some(()),
        _ => None,
    })
    .await;

    let persisted = store.get_message(msg_id).unwrap();
    assert_eq!(persisted.status, MessageStatus::Cancelled);
    assert!(
        !persisted.content.is_empty(),
        "partial streamed text should be preserved"
    );

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn provider_save_deduplicates_stop_reconciles_stuck_streaming_and_empty_quick_ask_streams() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 16))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // 1. SaveProviderConfig with a fresh ProviderId updates the existing Ollama row in place
    //    without duplicating ProviderKind::Ollama.
    let mut custom_ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
    custom_ollama.base_url = "http://127.0.0.1:19999".into();
    custom_ollama.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig {
            config: custom_ollama,
        })
        .unwrap();
    let updated_providers = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| {
                p.kind == ProviderKind::Ollama && p.base_url == "http://127.0.0.1:19999"
            }) =>
        {
            Some(providers)
        }
        _ => None,
    })
    .await;
    let ollama_rows: Vec<&ProviderConfig> = updated_providers
        .iter()
        .filter(|p| p.kind == ProviderKind::Ollama)
        .collect();
    assert_eq!(
        ollama_rows.len(),
        1,
        "SaveProviderConfig must update existing kind row in place without duplicates"
    );
    assert_eq!(ollama_rows[0].base_url, "http://127.0.0.1:19999");

    // 2. StopGeneration reconciles an orphaned MessageStatus::Streaming row in SQLite to Cancelled.
    let orphan_conv = shale_core::Conversation::new("Orphaned Stream");
    let orphan_cid = orphan_conv.id;
    let mut orphan_tree = shale_core::ConversationTree::new(orphan_conv);
    let u_id = orphan_tree
        .insert_message(shale_core::Message::user(orphan_cid, None, "Hello"))
        .unwrap();
    let stuck_msg = shale_core::Message::assistant(
        orphan_cid,
        Some(u_id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "partial...",
        MessageStatus::Streaming,
    );
    let stuck_mid = stuck_msg.id;
    orphan_tree.insert_message(stuck_msg).unwrap();
    store.save_tree(&orphan_tree).unwrap();

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: orphan_cid,
            message_id: Some(stuck_mid),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == orphan_cid && message_id == stuck_mid => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_message(stuck_mid).unwrap().status,
        MessageStatus::Cancelled
    );

    // 3. PromoteQuickAsk with empty response persists and triggers live streaming generation.
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;
    let model = MOCK_ARENA_MODELS[0].0.to_owned();
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: None,
            prompt: "What does Pin guarantee in Rust?".into(),
            response: String::new(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let promoted_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree }
            if tree
                .conversation()
                .title
                .contains("What does Pin guarantee") =>
        {
            Some(tree)
        }
        _ => None,
    })
    .await;
    let qa_cid = promoted_tree.conversation().id;

    let qa_assistant_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == qa_cid => Some(message_id),
        CoreEvent::StreamError { error, .. } => {
            panic!("unexpected quick ask stream error: {error}")
        }
        _ => None,
    })
    .await;

    let persisted_qa = store.get_message(qa_assistant_id).unwrap();
    assert_eq!(persisted_qa.status, MessageStatus::Complete);
    let expected: String = expected_response_tokens(&model, 16, DEFAULT_SEED).concat();
    assert_eq!(persisted_qa.content, expected);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn stop_generation_persists_partial_usage_and_nonzero_tps() {
    // Slow stream (20 tok/s, 80 tokens -> ~4s) so we collect multiple deltas then cancel mid-stream.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(20.0, 5, 80))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Cancelled Partial Usage".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write a long explanation that we will stop midway.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    // Collect several non-empty deltas so partial output tokens are substantial.
    let mut target_msg_id = None;
    let mut delta_count = 0usize;
    let msg_id = tokio::time::timeout(Duration::from_secs(4), async {
        while delta_count < 6 {
            if let Some(CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                ..
            }) = rx.recv().await
                && conversation_id == conv_id
                && !text_delta.is_empty()
            {
                target_msg_id = Some(message_id);
                delta_count += 1;
            }
        }
        target_msg_id.expect("received message_id")
    })
    .await
    .expect("should receive multiple stream deltas before stop");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();

    let (ev_usage, ev_latency) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage,
            latency,
            pricing: _,
            status: MessageStatus::Cancelled,
        } if conversation_id == conv_id && message_id == msg_id => Some((usage, latency)),
        _ => None,
    })
    .await;

    let usage = ev_usage.expect("cancelled stream with partial text must report estimated usage");
    assert!(
        usage.output_tokens > 0,
        "partial output tokens must be > 0, got {:?}",
        usage
    );
    let latency = ev_latency.expect("cancelled stream with partial text must report latency");
    assert!(
        latency.tokens_per_sec >= 0.5,
        "partial tok/s must be positive (never 0 tok/s), got {}",
        latency.tokens_per_sec
    );

    // Persisted SQLite message and conversation active-path usage must include the partial tokens.
    let persisted = store.get_message(msg_id).unwrap();
    assert_eq!(persisted.status, MessageStatus::Cancelled);
    assert_eq!(persisted.usage, Some(usage));
    assert_eq!(persisted.latency, Some(latency));

    let reloaded_tree = store.load_tree(conv_id).unwrap();
    let session_usage = reloaded_tree.active_path_usage();
    assert!(
        session_usage.output_tokens >= usage.output_tokens,
        "Session usage must include cancelled turn's partial output tokens"
    );

    handle.shutdown();
    mock.shutdown().await;
}

/// Text before a lone `</think>` turns out to be reasoning. A stopped reply must still be
/// timed from the moment the model began to write, in chat and in Arena.
#[tokio::test]
async fn stopped_replies_with_unmarked_reasoning_are_timed_from_its_start() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const HOLD: Duration = Duration::from_millis(200);
    const MODEL: &str = "deepseek-r1";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
                for content in ["Let me think about this.", "</think>The answer."] {
                    let chunk = serde_json::json!({
                        "choices": [{ "index": 0, "delta": { "content": content } }]
                    });
                    let _ = socket
                        .write_all(format!("data: {chunk}\n\n").as_bytes())
                        .await;
                    tokio::time::sleep(HOLD).await;
                }
                // Keep the reply open until the client stops it.
                while socket.read(&mut buf).await.is_ok_and(|n| n > 0) {}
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
    let kind = ProviderKind::OpenAiCompatible;
    configure_openai_compat_provider(&handle, &mut rx, base_url, kind).await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: shale_core::ConversationId::new(),
            parent_id: None,
            content: "Think, then answer.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: kind,
            model_id: MODEL.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let (conversation_id, message_id) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                ..
            } if text_delta.contains("answer") => Some((conversation_id, message_id)),
            _ => None,
        })
        .await;
    handle
        .send(AppCommand::StopGeneration {
            conversation_id,
            message_id: Some(message_id),
        })
        .unwrap();
    let chat = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished { usage, latency, .. } => Some((usage, latency)),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "Think, then answer.".into(),
            targets: vec![ArenaTarget::new(kind, MODEL, ModelParams::default())],
        })
        .unwrap();
    let session_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaDelta {
            session_id,
            text_delta,
            ..
        } if text_delta.contains("answer") => Some(session_id),
        _ => None,
    })
    .await;
    handle.send(AppCommand::StopArena { session_id }).unwrap();
    let arena = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaColumnFinished { usage, latency, .. } => Some((usage, latency)),
        _ => None,
    })
    .await;

    for (view, (usage, latency)) in [("chat", chat), ("arena", arena)] {
        let tokens = usage.expect("estimated usage").output_tokens;
        let latency = latency.expect("latency");
        let rate = latency.measured_tokens_per_sec().expect(view);
        // The text was written over at least `HOLD`, give or take network jitter.
        let fastest = tokens as f64 / (HOLD.as_secs_f64() * 0.75);
        assert!(rate <= fastest, "{view}: {rate} > {fastest}, {latency:?}");
    }

    handle.shutdown();
    server.abort();
}
