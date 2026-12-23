use super::helpers::*;
use super::*;

#[tokio::test]
async fn run_arena_4_models_parallel_and_pick_winner() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(400.0, 5, 24))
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

    let targets: Vec<ArenaTarget> = MOCK_ARENA_MODELS
        .iter()
        .map(|(model_id, _, _, _)| ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAiCompatible,
            model_id: (*model_id).to_owned(),
            params: ModelParams::default(),
        })
        .collect();

    handle
        .send(AppCommand::RunArena {
            prompt: "Compare lock-free queues vs channels in Rust.".into(),
            targets,
        })
        .unwrap();

    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session } => {
            assert_eq!(session.columns.len(), 4);
            Some(session.id)
        }
        _ => None,
    })
    .await;

    let mut col_text: HashMap<usize, String> = HashMap::new();
    let mut finished_cols: HashMap<
        usize,
        (
            Option<shale_core::TokenUsage>,
            Option<shale_core::ResponseLatency>,
        ),
    > = HashMap::new();

    tokio::time::timeout(Duration::from_secs(10), async {
        while finished_cols.len() < 4 {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaDelta {
                    session_id: sid,
                    column_index,
                    text_delta,
                    ..
                } if sid == session_id => {
                    col_text
                        .entry(column_index)
                        .or_default()
                        .push_str(&text_delta);
                }
                CoreEvent::ArenaColumnFinished {
                    session_id: sid,
                    column_index,
                    usage,
                    latency,
                    status,
                    ..
                } if sid == session_id => {
                    assert_eq!(
                        status,
                        MessageStatus::Complete,
                        "column {column_index} did not complete cleanly"
                    );
                    finished_cols.insert(column_index, (usage, latency));
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for all 4 arena columns");

    for (idx, (model_id, _, _, _)) in MOCK_ARENA_MODELS.iter().enumerate() {
        let expected: String = expected_response_tokens(model_id, 24, DEFAULT_SEED).concat();
        assert_eq!(
            col_text.get(&idx).map(String::as_str),
            Some(expected.as_str()),
            "column {idx} ({model_id}) dropped or altered tokens"
        );
        let (usage, latency) = &finished_cols[&idx];
        assert!(usage.is_some(), "column {idx} missing usage");
        assert!(latency.is_some(), "column {idx} missing latency");
    }

    // Pick column 2 as winner and verify persisted
    handle
        .send(AppCommand::PickArenaWinner {
            session_id,
            column_index: 2,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaWinnerPicked {
            session_id: sid,
            column_index: 2,
        } if sid == session_id => Some(()),
        _ => None,
    })
    .await;

    let saved = store.load_arena_session(session_id).unwrap();
    assert_eq!(saved.winner, Some(2));

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn promote_quick_ask_and_import_zed_theme_work_end_to_end() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            prompt: "What is the complexity of Vec::push?".into(),
            response: "Amortized O(1) time.".into(),
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            usage: None,
            latency: None,
        })
        .unwrap();

    let promoted = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(promoted.len(), 2);
    assert_eq!(
        promoted.current_active_path()[1].content,
        "Amortized O(1) time."
    );

    let zed_json = r##"{
        "name": "Nord Test",
        "themes": [{
            "name": "Nord Dark",
            "appearance": "dark",
            "style": {
                "background": "#2e3440",
                "surface.background": "#3b4252",
                "text": "#eceff4",
                "text.accent": "#88c0d0"
            }
        }]
    }"##;
    handle
        .send(AppCommand::ImportZedTheme {
            json: zed_json.into(),
        })
        .unwrap();
    let themes = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ThemesImported { themes } => Some(themes),
        _ => None,
    })
    .await;
    assert_eq!(themes.len(), 1);
    assert_eq!(themes[0].name, "Nord Dark");

    handle.shutdown();
}

#[tokio::test]
async fn cancelling_active_4_column_arena_aborts_all_streams_and_empties_active_arenas() {
    // Slow stream (10 tok/s, 80 tokens -> ~8s) so cancellation deterministically cuts it short.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(10.0, 5, 80))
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

    let targets: Vec<ArenaTarget> = MOCK_ARENA_MODELS
        .iter()
        .map(|(model_id, _, _, _)| ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAiCompatible,
            model_id: (*model_id).to_owned(),
            params: ModelParams::default(),
        })
        .collect();

    handle
        .send(AppCommand::RunArena {
            prompt: "Long Arena run to be cancelled.".into(),
            targets: targets.clone(),
        })
        .unwrap();

    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session } => Some(session.id),
        _ => None,
    })
    .await;

    // Wait for at least one ArenaDelta so we know streams are actively running.
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaDelta {
            session_id: sid, ..
        } if sid == session_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(handle.active_arena_count(), 1);

    // 1. Issue StopGeneration with no active chat stream -> MUST NOT cancel the active Arena (#106).
    handle
        .send(AppCommand::StopGeneration {
            conversation_id: shale_core::ConversationId::new(),
            message_id: None,
        })
        .unwrap();

    // 2. Issue StopArena for an unrelated session ID -> MUST NOT cancel the active Arena.
    handle
        .send(AppCommand::StopArena {
            session_id: shale_core::ArenaSessionId::new(),
        })
        .unwrap();

    // Confirm the active Arena keeps streaming deltas after both unrelated stop commands.
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaDelta {
            session_id: sid, ..
        } if sid == session_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        handle.active_arena_count(),
        1,
        "StopGeneration and unrelated StopArena must not cancel the active Arena"
    );

    // 3. Issue StopArena for the active session_id -> must cancel all 4 columns promptly.
    handle.send(AppCommand::StopArena { session_id }).unwrap();

    let mut cancelled_cols = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        while cancelled_cols < 4 {
            if let CoreEvent::ArenaColumnFinished {
                session_id: sid,
                status,
                ..
            } = rx.recv().await.expect("channel closed")
                && sid == session_id
            {
                assert_eq!(status, MessageStatus::Cancelled);
                cancelled_cols += 1;
            }
        }
    })
    .await
    .expect("all 4 Arena columns should cancel promptly");

    assert_eq!(
        handle.active_arena_count(),
        0,
        "active_arenas must be completely empty after Arena cancellation"
    );

    // Also verify starting a second Arena cancels the first and leaves active_arenas empty once finished.
    let fast_mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 8))
        .await
        .expect("spawn fast mock");
    // Run a slow Arena 1, then immediately supersede with Arena 2.
    handle
        .send(AppCommand::RunArena {
            prompt: "Superseded Arena 1".into(),
            targets: targets.clone(),
        })
        .unwrap();
    let sess1 = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session } => Some(session.id),
        _ => None,
    })
    .await;

    configure_openai_compat_provider(
        &handle,
        &mut rx,
        fast_mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    handle
        .send(AppCommand::RunArena {
            prompt: "Superseding Arena 2".into(),
            targets,
        })
        .unwrap();
    let sess2 = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session } if session.id != sess1 => Some(session.id),
        _ => None,
    })
    .await;

    let mut sess1_done = 0usize;
    let mut sess2_done = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while sess1_done < 4 || sess2_done < 4 {
            if let CoreEvent::ArenaColumnFinished {
                session_id: sid,
                status,
                ..
            } = rx.recv().await.expect("channel closed")
            {
                if sid == sess1 {
                    assert_eq!(status, MessageStatus::Cancelled);
                    sess1_done += 1;
                } else if sid == sess2 {
                    assert_eq!(status, MessageStatus::Complete);
                    sess2_done += 1;
                }
            }
        }
    })
    .await
    .expect("superseded Arena 1 should cancel and Arena 2 should complete");

    assert_eq!(
        handle.active_arena_count(),
        0,
        "active_arenas must be empty after superseded + completed Arena sessions"
    );

    handle.shutdown();
    mock.shutdown().await;
    fast_mock.shutdown().await;
}

#[tokio::test]
async fn quick_ask_streams_in_place_cancels_cleanly_and_promotes_without_re_streaming() {
    let fast_mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 16))
        .await
        .expect("spawn fast mock server");
    let slow_mock = spawn_mock_server(MockServerConfig::ephemeral(8.0, 10, 64))
        .await
        .expect("spawn slow mock server");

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
        fast_mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;
    let model = MOCK_ARENA_MODELS[0].0.to_owned();

    let window_id = WindowId::new();

    // 1. RunQuickAsk streams deltas in place without creating any persisted conversation.
    handle
        .send(AppCommand::RunQuickAsk {
            window_id,
            request_id: 1,
            prompt: "Explain Rust Pin in one sentence.".into(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
        })
        .unwrap();

    let mut streamed = String::new();
    let latency = loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for quick ask stream")
            .expect("event channel closed");
        match ev {
            CoreEvent::QuickAskDelta {
                request_id: 1,
                text_delta,
                ..
            } => streamed.push_str(&text_delta),
            CoreEvent::QuickAskCompleted {
                request_id: 1,
                latency,
                status,
                ..
            } => {
                assert_eq!(status, MessageStatus::Complete);
                break latency;
            }
            CoreEvent::QuickAskError { error, .. } => {
                panic!("unexpected quick ask error: {error}");
            }
            _ => {}
        }
    };
    assert!(
        !streamed.trim().is_empty(),
        "expected non-empty in-place Quick Ask answer"
    );
    assert!(latency.is_some(), "expected Quick Ask latency metrics");
    assert!(
        store.list_conversations().unwrap().is_empty(),
        "in-place Quick Ask must not create a persisted conversation"
    );

    // 2. CancelQuickAsk cleanly stops an active in-place stream.
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        slow_mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;
    handle
        .send(AppCommand::RunQuickAsk {
            window_id,
            request_id: 2,
            prompt: "Write a long treatise on B-trees.".into(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
        })
        .unwrap();

    let _first_chunk = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskDelta {
            request_id: 2,
            text_delta,
            ..
        } if !text_delta.is_empty() => Some(text_delta),
        CoreEvent::QuickAskError { error, .. } => {
            panic!("unexpected slow quick ask error: {error}")
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::CancelQuickAsk {
            window_id,
            request_id: Some(2),
        })
        .unwrap();

    let cancel_status = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::QuickAskCompleted {
            request_id: 2,
            status,
            ..
        } => Some(status),
        _ => None,
    })
    .await;
    assert_eq!(cancel_status, MessageStatus::Cancelled);

    // 3. Promoting the streamed Quick Ask answer persists it directly into a full conversation,
    //    preserving usage and latency metadata.
    let expected_usage = shale_core::TokenUsage {
        input_tokens: 18,
        output_tokens: 42,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        reasoning_tokens: 0,
    };
    let expected_latency = shale_core::ResponseLatency::from_metrics(55, 420, 42);
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            prompt: "Explain Rust Pin in one sentence.".into(),
            response: streamed.clone(),
            provider: ProviderKind::OpenAiCompatible,
            model_id: model,
            usage: Some(expected_usage),
            latency: Some(expected_latency),
        })
        .unwrap();

    let promoted = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(promoted.len(), 2);
    assert_eq!(promoted.current_active_path()[1].content, streamed);
    assert_eq!(
        promoted.current_active_path()[1].status,
        MessageStatus::Complete
    );
    assert_eq!(
        promoted.current_active_path()[1].usage.as_ref(),
        Some(&expected_usage)
    );
    assert_eq!(
        promoted.current_active_path()[1].latency,
        Some(expected_latency)
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_asks_in_two_windows_run_independently() {
    // About 1.6 s per answer, so the runs overlap for certain.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(25.0, 5, 40))
        .await
        .expect("spawn mock server");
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
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    let window_a = WindowId::new();
    let window_b = WindowId::new();
    let run = |window_id, request_id| {
        handle
            .send(AppCommand::RunQuickAsk {
                window_id,
                request_id,
                prompt: "Explain Rust Pin.".into(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: MOCK_ARENA_MODELS[0].0.to_owned(),
                params: ModelParams::default(),
            })
            .unwrap();
    };

    // Both windows use request id 1, as real windows do. B starts while A is streaming.
    run(window_a, 1);
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskDelta { window_id, .. } if window_id == window_a => Some(()),
        _ => None,
    })
    .await;
    run(window_b, 1);

    // Once B streams, a newer request in A supersedes only A's first one.
    let mut a_sent_second = false;
    let mut b_text = String::new();
    let mut completed = Vec::new();
    while completed.len() < 3 {
        let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for both Quick Ask streams")
            .expect("event channel closed");
        match ev {
            CoreEvent::QuickAskDelta {
                window_id,
                text_delta,
                ..
            } if window_id == window_b => {
                b_text.push_str(&text_delta);
                if !a_sent_second {
                    a_sent_second = true;
                    run(window_a, 2);
                }
            }
            CoreEvent::QuickAskCompleted {
                window_id,
                request_id,
                status,
                ..
            } => {
                completed.push((window_id, request_id, status));
                // Neither a cancel without a request id nor a promotion in A may stop B.
                let from_a = match completed.len() {
                    1 => AppCommand::CancelQuickAsk {
                        window_id: window_a,
                        request_id: None,
                    },
                    2 => AppCommand::PromoteQuickAsk {
                        window_id: window_a,
                        prompt: "Earlier question".into(),
                        response: "Earlier answer".into(),
                        provider: ProviderKind::OpenAiCompatible,
                        model_id: MOCK_ARENA_MODELS[0].0.to_owned(),
                        usage: None,
                        latency: None,
                    },
                    _ => continue,
                };
                handle.send(from_a).unwrap();
            }
            CoreEvent::QuickAskError { error, .. } => panic!("unexpected error: {error}"),
            _ => {}
        }
    }

    assert_eq!(
        completed,
        vec![
            (window_a, 1, MessageStatus::Cancelled),
            (window_a, 2, MessageStatus::Cancelled),
            (window_b, 1, MessageStatus::Complete),
        ]
    );
    assert!(!b_text.trim().is_empty(), "B must receive its own answer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_arena_and_stop_generation_are_mutually_isolated() {
    // Moderate stream (25 tok/s, 25 tokens -> ~1s) so both streams overlap deterministically
    // while the un-cancelled stream finishes quickly in CI.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(25.0, 5, 25))
        .await
        .expect("spawn mock server");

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
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    // Create a conversation for concurrent chat streaming.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Concurrent Chat".into()),
            folder_id: None,
            preset_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    let targets = vec![
        ArenaTarget::new(
            ProviderKind::OpenAiCompatible,
            MOCK_ARENA_MODELS[0].0,
            ModelParams::default(),
        ),
        ArenaTarget::new(
            ProviderKind::OpenAiCompatible,
            MOCK_ARENA_MODELS[1].0,
            ModelParams::default(),
        ),
    ];

    // Part A: Start both Chat and Arena; StopArena cancels ONLY Arena while Chat completes.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Keep streaming while arena stops".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    handle
        .send(AppCommand::RunArena {
            prompt: "Stop this arena only".into(),
            targets: targets.clone(),
        })
        .unwrap();

    let mut chat_msg_id = None;
    let mut arena_session_id = None;
    let mut arena_got_delta = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(chat_msg_id.is_some() && arena_got_delta) {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id,
                    ..
                } if conversation_id == conv_id => {
                    chat_msg_id = Some(message_id);
                }
                CoreEvent::ArenaStarted { session } => {
                    arena_session_id = Some(session.id);
                }
                CoreEvent::ArenaDelta { session_id, .. }
                    if arena_session_id == Some(session_id) =>
                {
                    arena_got_delta = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("both chat and arena should start streaming");

    let sid = arena_session_id.expect("arena session started");
    let mid = chat_msg_id.expect("chat stream started");

    handle
        .send(AppCommand::StopArena { session_id: sid })
        .unwrap();

    let mut arena_cancelled = 0usize;
    let mut chat_status = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while arena_cancelled < 2 || chat_status.is_none() {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaColumnFinished {
                    session_id, status, ..
                } if session_id == sid => {
                    assert_eq!(status, MessageStatus::Cancelled);
                    arena_cancelled += 1;
                }
                CoreEvent::StreamFinished {
                    conversation_id,
                    message_id,
                    status,
                    ..
                } if conversation_id == conv_id && message_id == mid => {
                    chat_status = Some(status);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("arena should cancel and chat should finish");
    assert_eq!(
        chat_status,
        Some(MessageStatus::Complete),
        "StopArena must NOT cancel a concurrently streaming chat conversation"
    );

    // Part B: Start both Chat and Arena; StopGeneration cancels ONLY Chat while Arena completes.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(mid),
            content: "Stop this chat only".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    handle
        .send(AppCommand::RunArena {
            prompt: "Keep streaming while chat stops".into(),
            targets,
        })
        .unwrap();

    let mut chat2_msg_id = None;
    let mut arena2_session_id = None;
    let mut arena2_got_delta = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(chat2_msg_id.is_some() && arena2_got_delta) {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id,
                    ..
                } if conversation_id == conv_id && message_id != mid => {
                    chat2_msg_id = Some(message_id);
                }
                CoreEvent::ArenaStarted { session } if session.id != sid => {
                    arena2_session_id = Some(session.id);
                }
                CoreEvent::ArenaDelta { session_id, .. }
                    if arena2_session_id == Some(session_id) =>
                {
                    arena2_got_delta = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("second chat and arena should start streaming");

    let sid2 = arena2_session_id.expect("second arena session started");
    let mid2 = chat2_msg_id.expect("second chat stream started");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(mid2),
        })
        .unwrap();

    let mut arena2_completed = 0usize;
    let mut chat2_status = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while arena2_completed < 2 || chat2_status.is_none() {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaColumnFinished {
                    session_id, status, ..
                } if session_id == sid2 => {
                    assert_eq!(
                        status,
                        MessageStatus::Complete,
                        "StopGeneration must NOT cancel a concurrently streaming Arena"
                    );
                    arena2_completed += 1;
                }
                CoreEvent::StreamFinished {
                    conversation_id,
                    message_id,
                    status,
                    ..
                } if conversation_id == conv_id && message_id == mid2 => {
                    chat2_status = Some(status);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("chat should cancel and arena should complete");
    assert_eq!(chat2_status, Some(MessageStatus::Cancelled));
    assert_eq!(handle.active_arena_count(), 0);

    drop(handle);
}
