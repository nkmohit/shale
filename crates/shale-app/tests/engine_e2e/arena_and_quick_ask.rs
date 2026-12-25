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
            window_id: shale_core::WindowId::new(),
            prompt: "Compare lock-free queues vs channels in Rust.".into(),
            targets,
        })
        .unwrap();

    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => {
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

    // Pick column 2 as winner in blind mode and verify persisted
    handle
        .send(AppCommand::PickArenaWinner {
            session_id,
            column_index: 2,
            blind: true,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaWinnerPicked {
            session_id: sid,
            column_index: 2,
            blind: true,
        } if sid == session_id => Some(()),
        _ => None,
    })
    .await;

    let saved = store.load_arena_session(session_id).unwrap();
    assert_eq!(saved.winner, Some(2));
    assert!(saved.winner_blind);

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
            conversation_id: None,
            prompt: "What is the complexity of Vec::push?".into(),
            response: "Amortized O(1) time.".into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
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

    // A theme with unreadable text is corrected before it is saved, and the user is told (#686).
    handle
        .send(AppCommand::ImportZedTheme {
            json: r##"{"name": "x", "themes": [{
                "name": "Faint",
                "appearance": "dark",
                "style": { "background": "#1e1e2e", "text.muted": "#ffffff40" }
            }]}"##
                .into(),
        })
        .unwrap();
    let message = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Theme Imported" && message.contains("Faint") => Some(message),
        _ => None,
    })
    .await;
    assert!(
        message.contains("Faint: Adjusted for readability: muted text"),
        "{message}"
    );
    let saved: Vec<shale_core::ShaleThemeTokens> = store
        .get_setting_json("ui.imported_themes_json")
        .unwrap()
        .unwrap();
    let faint = saved.iter().find(|theme| theme.name == "Faint").unwrap();
    assert!(faint.text_muted.contrast_ratio(faint.surface) >= 4.5);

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
            window_id: shale_core::WindowId::new(),
            prompt: "Long Arena run to be cancelled.".into(),
            targets: targets.clone(),
        })
        .unwrap();

    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
        _ => None,
    })
    .await;

    // Wait for text in every column, so that each one has output to account for when stopped.
    let mut columns_with_text = std::collections::HashSet::new();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaDelta {
            session_id: sid,
            column_index,
            text_delta,
            ..
        } if sid == session_id && !text_delta.trim().is_empty() => {
            columns_with_text.insert(column_index);
            (columns_with_text.len() == 4).then_some(())
        }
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

    // Stopped columns were billed for their partial output, so each one must report an
    // estimate and the cost summary must grow by all of them (#540).
    let mut cancelled_cols = 0usize;
    let mut stopped_output_tokens = 0u64;
    let mut latest_summary: Option<shale_core::CostSummary> = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        while cancelled_cols < 4 || latest_summary.as_ref().is_none_or(|s| s.total_requests < 4) {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaColumnFinished {
                    session_id: sid,
                    column_index,
                    status,
                    usage,
                    ..
                } if sid == session_id => {
                    assert_eq!(status, MessageStatus::Cancelled);
                    let usage = usage
                        .unwrap_or_else(|| panic!("stopped column {column_index} has no usage"));
                    assert!(usage.output_tokens > 0);
                    stopped_output_tokens += usage.output_tokens;
                    cancelled_cols += 1;
                }
                CoreEvent::CostSummaryUpdated { summary, .. } => latest_summary = Some(summary),
                _ => {}
            }
        }
    })
    .await
    .expect("all 4 Arena columns should cancel promptly and be counted");
    assert_eq!(
        latest_summary.unwrap().total_usage.output_tokens,
        stopped_output_tokens
    );

    assert_eq!(
        handle.active_arena_count(),
        0,
        "active_arenas must be completely empty after Arena cancellation"
    );

    // Also verify starting a second Arena cancels the first and leaves active_arenas empty once finished.
    let fast_mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 8))
        .await
        .expect("spawn fast mock");
    let window_id = shale_core::WindowId::new();
    // Run a slow Arena 1, then immediately supersede with Arena 2.
    handle
        .send(AppCommand::RunArena {
            window_id,
            prompt: "Superseded Arena 1".into(),
            targets: targets.clone(),
        })
        .unwrap();
    let sess1 = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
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
            window_id,
            prompt: "Superseding Arena 2".into(),
            targets,
        })
        .unwrap();
    let sess2 = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } if session.id != sess1 => Some(session.id),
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

/// Starts an Arena on the gated mock server and returns once column 0 has
/// finished and column 1 has streamed its partial text.
async fn start_gated_arena(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    base_url: String,
    second_model: &str,
) -> shale_core::ArenaSessionId {
    wait_bootstrap(rx).await;
    configure_openai_compat_provider(handle, rx, base_url, ProviderKind::OpenAi).await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: ProviderKind::OpenAi.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-gated-arena"),
        })
        .unwrap();
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAi) => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "One fast and one slow model".into(),
            targets: ["gpt-4o", second_model]
                .map(|m| ArenaTarget::new(ProviderKind::OpenAi, m, ModelParams::default()))
                .to_vec(),
        })
        .unwrap();
    let mut session_id = None;
    let mut fast_finished = false;
    let mut slow_text = String::new();
    recv_until(rx, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::ArenaStarted { session, .. } => session_id = Some(session.id),
            CoreEvent::ArenaColumnFinished {
                column_index,
                status,
                ..
            } => {
                assert_eq!((column_index, status), (0, MessageStatus::Complete));
                fast_finished = true;
            }
            CoreEvent::ArenaDelta {
                column_index: 1,
                text_delta,
                ..
            } => slow_text.push_str(&text_delta),
            _ => {}
        }
        (fast_finished && slow_text == GATED_PARTIAL_TEXT).then_some(())
    })
    .await;
    session_id.expect("ArenaStarted precedes column events")
}

#[tokio::test]
async fn picking_a_winner_as_the_last_column_finishes_keeps_every_column_terminal() {
    let (base_url, gate, server) = spawn_gated_mock_server().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    let session_id = start_gated_arena(&handle, &mut rx, base_url, "gpt-4.1").await;

    handle
        .send(AppCommand::PickArenaWinner {
            session_id,
            column_index: 0,
            blind: false,
        })
        .unwrap();
    gate.send(true).unwrap();

    let mut picked = false;
    let mut finished = false;
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::ArenaWinnerPicked { .. } => picked = true,
            CoreEvent::ArenaColumnFinished { status, .. } => {
                assert_eq!(status, MessageStatus::Complete);
                finished = true;
            }
            _ => {}
        }
        (picked && finished).then_some(())
    })
    .await;

    let saved = store.load_arena_session(session_id).unwrap();
    assert_eq!(saved.winner, Some(0));
    for column in &saved.columns {
        assert_eq!(column.status, MessageStatus::Complete);
        assert_eq!(column.content, format!("{GATED_PARTIAL_TEXT} Done."));
        assert!(column.usage.is_some() && column.cost_usd.is_some());
    }

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn arena_column_that_fails_mid_stream_is_counted_in_the_cost_summary() {
    let (base_url, gate, server) = spawn_gated_mock_server().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    // Any model other than the two the server completes loses its connection.
    let session_id = start_gated_arena(&handle, &mut rx, base_url, "gpt-4o-mini").await;
    gate.send(true).unwrap();

    let (usage, cost_usd, latency) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaColumnFinished {
            column_index: 1,
            status,
            usage,
            cost_usd,
            latency,
            ..
        } => {
            assert!(matches!(status, MessageStatus::Error(_)), "{status:?}");
            Some((usage, cost_usd, latency))
        }
        _ => None,
    })
    .await;
    assert!(usage.expect("estimated usage").output_tokens > 0);
    assert!(cost_usd.expect("estimated cost") > 0.0);
    assert!(latency.is_some());

    let summary = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } if summary.total_requests == 2 => {
            Some(summary)
        }
        _ => None,
    })
    .await;
    let saved = store.load_arena_session(session_id).unwrap();
    assert!((summary.total_cost_usd - saved.total_cost_usd()).abs() < 1e-12);

    handle.shutdown();
    server.abort();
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
        provider_cost_usd: None,
    };
    let expected_latency = shale_core::ResponseLatency::from_metrics(55, 420, 42);
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: None,
            prompt: "Explain Rust Pin in one sentence.".into(),
            response: streamed.clone(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model,
            model_chosen: false,
            params: ModelParams::default(),
            usage: Some(expected_usage),
            latency: Some(expected_latency),
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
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
                        conversation_id: None,
                        prompt: "Earlier question".into(),
                        response: "Earlier answer".into(),
                        reasoning: None,
                        response_status: None,
                        unsent_draft: None,
                        provider_id: None,
                        provider: ProviderKind::OpenAiCompatible,
                        model_id: MOCK_ARENA_MODELS[0].0.to_owned(),
                        model_chosen: false,
                        params: ModelParams::default(),
                        usage: None,
                        latency: None,
                        pricing: None,
                        preset_id: shale_core::ActivePreset::None,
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
            request_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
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
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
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
                CoreEvent::ArenaStarted { session, .. } => {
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
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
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
                CoreEvent::ArenaStarted { session, .. } if session.id != sid => {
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

#[tokio::test]
async fn arena_history_lists_reopens_and_deletes_persisted_sessions() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let make_session = |prompt: &str, minutes_ago: i64| {
        let mut col =
            shale_core::ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        col.content = "Answer".into();
        // As left behind by a crash in the middle of a run.
        col.status = MessageStatus::Streaming;
        let mut session = shale_core::ArenaSession::new(prompt, vec![col.clone(), col]).unwrap();
        session.columns[1].status = MessageStatus::Complete;
        session.pick_winner(1).unwrap();
        session.created_at -= chrono::Duration::minutes(minutes_ago);
        store.save_arena_session(&session).unwrap();
        session
    };
    let older = make_session("Older question", 10);
    let newer = make_session("Newer question", 1);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let listed = |ev| match ev {
        CoreEvent::ArenaSessionsListed {
            sessions, has_more, ..
        } => Some((sessions, has_more)),
        _ => None,
    };
    handle
        .send(AppCommand::ListArenaSessions {
            window_id: shale_core::WindowId::new(),
            limit: 1,
        })
        .unwrap();
    let (sessions, has_more) = recv_until(&mut rx, Duration::from_secs(3), listed).await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, newer.id);
    assert_eq!(sessions[0].winner, Some(1));
    assert!(!sessions[0].is_running);
    assert!(has_more);

    handle
        .send(AppCommand::OpenArenaSession {
            window_id: shale_core::WindowId::new(),
            session_id: older.id,
        })
        .unwrap();
    let reopened = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaSessionLoaded { session, .. } => Some(session),
        _ => None,
    })
    .await;
    assert_eq!(reopened.id, older.id);
    assert_eq!(reopened.winner, Some(1));
    assert_eq!(reopened.columns[1].content, "Answer");
    assert_eq!(
        reopened.columns[0].status,
        MessageStatus::Cancelled,
        "an interrupted column must not reopen as live"
    );

    handle
        .send(AppCommand::DeleteArenaSession {
            session_id: older.id,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaSessionDeleted { session_id } if session_id == older.id => Some(()),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::ListArenaSessions {
            window_id: shale_core::WindowId::new(),
            limit: 10,
        })
        .unwrap();
    let (sessions, has_more) = recv_until(&mut rx, Duration::from_secs(3), listed).await;
    assert_eq!(sessions.len(), 1);
    assert!(!has_more);

    handle.shutdown();
}

#[tokio::test]
async fn arena_leaderboard_loads_and_refreshes_on_vote_and_delete() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let lb_event = |ev| match ev {
        CoreEvent::ArenaLeaderboard { leaderboard } => Some(leaderboard),
        _ => None,
    };

    // 1. Empty store returns empty standings.
    handle.send(AppCommand::LoadArenaLeaderboard).unwrap();
    let empty = recv_until(&mut rx, Duration::from_secs(3), lb_event).await;
    assert_eq!(empty.total_voted_sessions, 0);
    assert!(empty.standings.is_empty());

    // 2. Save two completed unvoted sessions; picking a winner broadcasts refreshed leaderboard.
    let make_completed = |prompt: &str, minutes_ago: i64, m0: &str, m1: &str| {
        let mut c0 = shale_core::ArenaColumn::new(ProviderKind::OpenAi, m0, ModelParams::default());
        c0.status = MessageStatus::Complete;
        c0.content = "A".into();
        let mut c1 =
            shale_core::ArenaColumn::new(ProviderKind::Anthropic, m1, ModelParams::default());
        c1.status = MessageStatus::Complete;
        c1.content = "B".into();
        let mut s = shale_core::ArenaSession::new(prompt, vec![c0, c1]).unwrap();
        s.created_at = chrono::Utc::now() - chrono::Duration::minutes(minutes_ago);
        store.save_arena_session(&s).unwrap();
        s
    };
    let s1 = make_completed("First", 10, "gpt-4.1", "claude-sonnet-4");
    let s2 = make_completed("Second", 5, "gpt-4.1", "claude-sonnet-4");

    handle
        .send(AppCommand::PickArenaWinner {
            session_id: s1.id,
            column_index: 0,
            blind: false,
        })
        .unwrap();
    let after_vote1 = recv_until(&mut rx, Duration::from_secs(3), lb_event).await;
    assert_eq!(after_vote1.total_voted_sessions, 1);
    assert_eq!(after_vote1.unvoted_sessions, 1);
    assert_eq!(after_vote1.standings[0].model_id, "gpt-4.1");
    assert_eq!(after_vote1.standings[0].wins, 1);

    handle
        .send(AppCommand::PickArenaWinner {
            session_id: s2.id,
            column_index: 1,
            blind: false,
        })
        .unwrap();
    let after_vote2 = recv_until(&mut rx, Duration::from_secs(3), lb_event).await;
    assert_eq!(after_vote2.total_voted_sessions, 2);
    assert_eq!(after_vote2.unvoted_sessions, 0);
    assert_eq!(after_vote2.head_to_head[0].wins_a, 1);
    assert_eq!(after_vote2.head_to_head[0].wins_b, 1);

    // 3. Deleting a voted session broadcasts refreshed leaderboard without that vote.
    handle
        .send(AppCommand::DeleteArenaSession { session_id: s1.id })
        .unwrap();
    let after_delete = recv_until(&mut rx, Duration::from_secs(3), lb_event).await;
    assert_eq!(after_delete.total_voted_sessions, 1);
    assert_eq!(after_delete.standings[0].model_id, "claude-sonnet-4");
    assert_eq!(after_delete.standings[0].wins, 1);

    handle.shutdown();
}

#[tokio::test]
async fn unreadable_arena_session_is_skipped_with_a_notice() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let save_session = |prompt: &str, minutes_ago: i64, tokens_per_sec: f64| {
        let mut col =
            shale_core::ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        col.status = MessageStatus::Complete;
        col.latency = Some(shale_core::ResponseLatency {
            ttft_ms: 1,
            total_ms: 2,
            tokens_per_sec,
        });
        let mut session = shale_core::ArenaSession::new(prompt, vec![col.clone(), col]).unwrap();
        session.created_at -= chrono::Duration::minutes(minutes_ago);
        store.save_arena_session(&session).unwrap();
        session.id
    };
    let older = save_session("Older question", 10, 1.0);
    // JSON has no NaN: it is written as null, which cannot be read back as a number.
    let unreadable = save_session("Unreadable question", 5, f64::NAN);
    assert!(store.load_arena_session(unreadable).is_err());
    let newer = save_session("Newer question", 1, 1.0);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // The skipped row still counts towards the page, so the older run stays reachable.
    for (limit, expected, expected_more) in
        [(2, vec![newer], true), (10, vec![newer, older], false)]
    {
        handle
            .send(AppCommand::ListArenaSessions {
                window_id: shale_core::WindowId::new(),
                limit,
            })
            .unwrap();
        let (sessions, has_more) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ArenaSessionsListed {
                sessions, has_more, ..
            } => Some((sessions, has_more)),
            _ => None,
        })
        .await;
        assert_eq!(sessions.iter().map(|s| s.id).collect::<Vec<_>>(), expected);
        assert_eq!(has_more, expected_more);
        let notice = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == "Arena History" => {
                Some(message)
            }
            _ => None,
        })
        .await;
        assert!(notice.starts_with("1 past Arena run could not be read"));
    }

    handle.shutdown();
}

#[tokio::test]
async fn arena_runs_of_two_windows_stream_side_by_side() {
    // Slow enough that the first run is still live when the second one starts and stops.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(60.0, 5, 60))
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

    let windows = [shale_core::WindowId::new(), shale_core::WindowId::new()];
    let mut runs = Vec::new();
    for window_id in windows {
        let target = ArenaTarget::new(
            ProviderKind::OpenAiCompatible,
            MOCK_ARENA_MODELS[0].0,
            ModelParams::default(),
        );
        handle
            .send(AppCommand::RunArena {
                window_id,
                prompt: "Which queue?".into(),
                targets: vec![target.clone(), target],
            })
            .unwrap();
        let (owner, session_id) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ArenaStarted { window_id, session } => Some((window_id, session.id)),
            _ => None,
        })
        .await;
        assert_eq!(owner, window_id);
        runs.push(session_id);
    }
    assert_eq!(handle.active_arena_count(), 2);

    handle
        .send(AppCommand::StopArena {
            session_id: runs[1],
        })
        .unwrap();
    let mut finished = Vec::new();
    let mut ended = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        // The end of a run is reported before the result of its last column.
        while ended.len() < 2 || finished.len() < 4 {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaColumnFinished {
                    session_id, status, ..
                } => finished.push((session_id, status)),
                CoreEvent::ArenaRunEnded { session_id } => ended.push(session_id),
                _ => {}
            }
        }
    })
    .await
    .expect("both runs end");
    assert_eq!(ended, [runs[1], runs[0]]);
    assert_eq!(
        finished,
        [
            (runs[1], MessageStatus::Cancelled),
            (runs[1], MessageStatus::Cancelled),
            (runs[0], MessageStatus::Complete),
            (runs[0], MessageStatus::Complete),
        ]
    );

    // Replies about past runs name the window that asked.
    handle
        .send(AppCommand::ListArenaSessions {
            window_id: windows[1],
            limit: 10,
        })
        .unwrap();
    handle
        .send(AppCommand::OpenArenaSession {
            window_id: windows[0],
            session_id: runs[1],
        })
        .unwrap();
    let mut answered = Vec::new();
    while answered.len() < 2 {
        answered.push(
            recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
                CoreEvent::ArenaSessionsListed { window_id, .. }
                | CoreEvent::ArenaSessionLoaded { window_id, .. } => Some(window_id),
                _ => None,
            })
            .await,
        );
    }
    assert_eq!(answered, [windows[1], windows[0]]);

    handle.shutdown();
    mock.shutdown().await;
}

/// The window of a run can be closed while the run goes on, so any window must be able to find it
/// in its list and stop it.
#[tokio::test]
async fn another_window_lists_and_stops_a_running_arena_run() {
    // More than a minute of output, so the run cannot end by itself during the test.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(20.0, 5, 2_000))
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

    let target = ArenaTarget::new(
        ProviderKind::OpenAiCompatible,
        MOCK_ARENA_MODELS[0].0,
        ModelParams::default(),
    );
    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "Which queue?".into(),
            targets: vec![target.clone(), target],
        })
        .unwrap();
    let mut arrived = [String::new(), String::new()];
    recv_until(&mut rx, Duration::from_secs(10), |ev| {
        if let CoreEvent::ArenaDelta {
            column_index,
            text_delta,
            ..
        } = ev
        {
            arrived[column_index].push_str(&text_delta);
        }
        arrived.iter().all(|text| !text.is_empty()).then_some(())
    })
    .await;

    let other_window = shale_core::WindowId::new();
    let list = || {
        handle
            .send(AppCommand::ListArenaSessions {
                window_id: other_window,
                limit: 10,
            })
            .unwrap();
    };
    let listed = |ev| match ev {
        CoreEvent::ArenaSessionsListed {
            window_id,
            sessions,
            ..
        } if window_id == other_window => Some(sessions),
        _ => None,
    };
    list();
    let rows = recv_until(&mut rx, Duration::from_secs(10), listed).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].is_running);

    let session_id = rows[0].id;
    handle.send(AppCommand::StopArena { session_id }).unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ArenaRunEnded { session_id: ended } if ended == session_id => Some(()),
        _ => None,
    })
    .await;
    list();
    let rows = recv_until(&mut rx, Duration::from_secs(10), listed).await;
    assert!(!rows[0].is_running);

    let saved = store.load_arena_session(session_id).unwrap();
    for (column, arrived) in saved.columns.iter().zip(&arrived) {
        assert_eq!(column.status, MessageStatus::Cancelled);
        assert!(column.content.starts_with(arrived.as_str()));
    }

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn running_arena_session_cannot_be_deleted_or_reopened() {
    // Slow stream so the run is still live while the commands are handled.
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
    let target = ArenaTarget::new(
        ProviderKind::OpenAiCompatible,
        MOCK_ARENA_MODELS[0].0,
        ModelParams::default(),
    );
    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "Slow question".into(),
            targets: vec![target.clone(), target],
        })
        .unwrap();
    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
        _ => None,
    })
    .await;

    for cmd in [
        AppCommand::DeleteArenaSession { session_id },
        AppCommand::OpenArenaSession {
            window_id: shale_core::WindowId::new(),
            session_id,
        },
    ] {
        handle.send(cmd).unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::Notification { title, .. } if title == "Arena Run In Progress" => Some(()),
            CoreEvent::ArenaSessionDeleted { .. } | CoreEvent::ArenaSessionLoaded { .. } => {
                panic!("a running session must be left alone")
            }
            _ => None,
        })
        .await;
    }
    assert!(store.load_arena_session(session_id).is_ok());

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn promote_quick_ask_and_arena_continue_switch_initiating_window_and_persist_after_reopen() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let db_path = tmp.path().join("promote_e2e.sqlite3");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).expect("open file store"));

    // Seed an existing conversation for Window 2 so we verify second-window selection isolation.
    let win2_conv = shale_core::Conversation::new("Window 2 Dedicated Chat");
    let win2_conv_id = win2_conv.id;
    let mut win2_tree = shale_core::ConversationTree::new(win2_conv);
    win2_tree
        .insert_message(shale_core::Message::user(
            win2_conv_id,
            None,
            "Keep this thread open in Window 2",
        ))
        .expect("insert win2 message");
    store.save_tree(&win2_tree).expect("save win2 tree");

    let (handle, mut rx_primary) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        test_engine_config(),
    );
    wait_bootstrap(&mut rx_primary).await;
    let mut rx_secondary = handle.event_broadcaster().subscribe();

    // Window 1 starts on a blank chat (`multi_window_scoped = true`, `accept_initial_conversation = false`).
    let mut win1 = shale_ui::ShaleUiState::default();
    win1.multi_window_scoped = true;
    win1.accept_initial_conversation = false;
    // Window 2 displays `win2_conv_id`.
    let mut win2 = shale_ui::ShaleUiState::default();
    win2.multi_window_scoped = true;
    win2.accept_initial_conversation = false;
    win2.active_tree = Some(win2_tree);

    // 1. Arena "Continue in chat" from blank Window 1 with pre-allocated ConversationId.
    let arena_conv_id = shale_core::ConversationId::new();
    win1.pending_conversation_id = Some(arena_conv_id);
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: win1.window_id,
            conversation_id: Some(arena_conv_id),
            prompt: "Compare lock-free queues and mutex queues".into(),
            response: "Lock-free queues avoid blocking but require careful memory reclamation."
                .into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send Arena PromoteQuickAsk");

    let mut win1_loaded = false;
    let mut win1_summary = false;
    let mut win2_loaded = false;
    let mut win2_summary = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(win1_loaded && win1_summary && win2_loaded && win2_summary) {
            tokio::select! {
                Some(ev) = rx_primary.recv(), if !(win1_loaded && win1_summary) => {
                    match &ev {
                        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == arena_conv_id => {
                            win1_loaded = true;
                        }
                        CoreEvent::ConversationSummaryUpdated { summary } if summary.id == arena_conv_id => {
                            win1_summary = true;
                        }
                        _ => {}
                    }
                    win1.apply_core_event(ev);
                }
                Ok(ev) = rx_secondary.recv(), if !(win2_loaded && win2_summary) => {
                    match &ev {
                        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == arena_conv_id => {
                            win2_loaded = true;
                        }
                        CoreEvent::ConversationSummaryUpdated { summary } if summary.id == arena_conv_id => {
                            win2_summary = true;
                        }
                        _ => {}
                    }
                    win2.apply_core_event(ev);
                }
            }
        }
    })
    .await
    .expect("both windows should receive Arena promotion events");

    assert_eq!(win1.active_conversation_id(), Some(arena_conv_id));
    assert_eq!(win1.pending_conversation_id, None);
    assert_eq!(win1.active_message_count(), 2);
    assert_eq!(
        win1.active_tree.as_ref().unwrap().current_active_path()[1].content,
        "Lock-free queues avoid blocking but require careful memory reclamation."
    );
    assert!(win1.conversations.iter().any(|c| c.id == arena_conv_id));
    assert_eq!(
        win2.active_conversation_id(),
        Some(win2_conv_id),
        "second window must keep its own conversation after Arena Continue in chat"
    );
    assert!(win2.conversations.iter().any(|c| c.id == arena_conv_id));

    // 2. Quick Ask "Open in full chat" from non-blank Window 1 replaces `arena_conv_id`.
    let qa_conv_id = shale_core::ConversationId::new();
    win1.pending_conversation_id = Some(qa_conv_id);
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: win1.window_id,
            conversation_id: Some(qa_conv_id),
            prompt: "How does SQLite FTS5 tokenize text?".into(),
            response: "FTS5 defaults to the unicode61 tokenizer with prefix indexing.".into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send Quick Ask PromoteQuickAsk");

    let mut qa_win1_loaded = false;
    let mut qa_win1_summary = false;
    let mut qa_win2_loaded = false;
    let mut qa_win2_summary = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(qa_win1_loaded && qa_win1_summary && qa_win2_loaded && qa_win2_summary) {
            tokio::select! {
                Some(ev) = rx_primary.recv(), if !(qa_win1_loaded && qa_win1_summary) => {
                    match &ev {
                        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == qa_conv_id => {
                            qa_win1_loaded = true;
                        }
                        CoreEvent::ConversationSummaryUpdated { summary } if summary.id == qa_conv_id => {
                            qa_win1_summary = true;
                        }
                        _ => {}
                    }
                    win1.apply_core_event(ev);
                }
                Ok(ev) = rx_secondary.recv(), if !(qa_win2_loaded && qa_win2_summary) => {
                    match &ev {
                        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == qa_conv_id => {
                            qa_win2_loaded = true;
                        }
                        CoreEvent::ConversationSummaryUpdated { summary } if summary.id == qa_conv_id => {
                            qa_win2_summary = true;
                        }
                        _ => {}
                    }
                    win2.apply_core_event(ev);
                }
            }
        }
    })
    .await
    .expect("both windows should receive Quick Ask promotion events");

    assert_eq!(win1.active_conversation_id(), Some(qa_conv_id));
    assert_eq!(win1.pending_conversation_id, None);
    assert_eq!(win1.active_message_count(), 2);
    assert_eq!(
        win1.active_tree.as_ref().unwrap().current_active_path()[1].content,
        "FTS5 defaults to the unicode61 tokenizer with prefix indexing."
    );
    assert!(win1.conversations.iter().any(|c| c.id == qa_conv_id));
    assert_eq!(
        win2.active_conversation_id(),
        Some(win2_conv_id),
        "second window must keep its own conversation after Quick Ask Open in full chat"
    );
    assert!(win2.conversations.iter().any(|c| c.id == qa_conv_id));

    handle.shutdown_and_wait().await;
    drop(store);

    // 3. Reopen SQLite + fresh engine and verify both promoted conversations persisted intact.
    let reopened_store =
        Arc::new(Store::open(&db_path, secrets.clone()).expect("reopen file store"));
    let (reopened_handle, mut reopened_rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        reopened_store,
        secrets,
        test_engine_config(),
    );
    let reopened_list = recv_until(&mut reopened_rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationsLoaded { conversations, .. } => Some(conversations),
        _ => None,
    })
    .await;
    assert!(reopened_list.iter().any(|c| c.id == arena_conv_id));
    assert!(reopened_list.iter().any(|c| c.id == qa_conv_id));
    assert!(reopened_list.iter().any(|c| c.id == win2_conv_id));

    reopened_handle
        .send(AppCommand::SelectConversation {
            conversation_id: arena_conv_id,
        })
        .expect("select persisted arena conv");
    let reloaded_arena = recv_until(&mut reopened_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == arena_conv_id => {
            Some(tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(reloaded_arena.len(), 2);
    assert_eq!(
        reloaded_arena.current_active_path()[1].content,
        "Lock-free queues avoid blocking but require careful memory reclamation."
    );

    reopened_handle
        .send(AppCommand::SelectConversation {
            conversation_id: qa_conv_id,
        })
        .expect("select persisted qa conv");
    let reloaded_qa = recv_until(&mut reopened_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == qa_conv_id => {
            Some(tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(reloaded_qa.len(), 2);
    assert_eq!(
        reloaded_qa.current_active_path()[1].content,
        "FTS5 defaults to the unicode61 tokenizer with prefix indexing."
    );

    reopened_handle.shutdown_and_wait().await;
}

/// A reply that was stopped or failed is saved as it is. It is neither marked complete nor
/// asked again, even when no text had arrived.
#[tokio::test]
async fn promote_quick_ask_keeps_the_status_of_an_unfinished_reply() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    for (response, status) in [
        ("Half an answer", MessageStatus::Cancelled),
        (
            "Half an answer",
            MessageStatus::Error("upstream 502".into()),
        ),
        ("", MessageStatus::Cancelled),
    ] {
        let conversation_id = shale_core::ConversationId::new();
        handle
            .send(AppCommand::PromoteQuickAsk {
                window_id: WindowId::new(),
                conversation_id: Some(conversation_id),
                prompt: "Explain WAL".into(),
                response: response.into(),
                reasoning: None,
                response_status: Some(status.clone()),
                unsent_draft: None,
                provider_id: None,
                provider: ProviderKind::OpenAi,
                model_id: "gpt-4.1".into(),
                model_chosen: false,
                params: ModelParams::default(),
                usage: None,
                latency: None,
                pricing: None,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conversation_id => {
                Some(())
            }
            _ => None,
        })
        .await;

        // The standalone window closes on this event, so the row must already be stored.
        let stored = store.load_tree(conversation_id).unwrap();
        let path = stored.current_active_path();
        assert_eq!(path.len(), 2);
        assert_eq!(path[1].content, response);
        assert_eq!(path[1].status, status);
    }
    handle.shutdown();
}

/// The standalone window quits the app after saving, so the text typed since the question has to
/// survive in the store until a main window shows it.
#[tokio::test]
async fn promote_quick_ask_offers_the_unsent_draft_until_a_window_takes_it() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let conversation_id = shale_core::ConversationId::new();
    let promotion = AppCommand::PromoteQuickAsk {
        window_id: WindowId::new(),
        conversation_id: Some(conversation_id),
        prompt: "Explain WAL".into(),
        response: "WAL appends frames".into(),
        reasoning: None,
        response_status: Some(MessageStatus::Complete),
        unsent_draft: Some("And checkpoints?".into()),
        provider_id: None,
        provider: ProviderKind::OpenAi,
        model_id: "gpt-4.1".into(),
        model_chosen: false,
        params: ModelParams::default(),
        usage: None,
        latency: None,
        pricing: None,
        preset_id: shale_core::ActivePreset::None,
    };
    handle.send(promotion).unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conversation_id => {
            Some(())
        }
        _ => None,
    })
    .await;
    let stored = store.load_tree(conversation_id).unwrap();
    assert_eq!(
        stored.current_active_path().len(),
        2,
        "the draft must not be stored as a message"
    );

    // Offered to every window until one has taken it, because the first may close before it shows
    // the text.
    for request_seq in 1..=2 {
        let window_id = WindowId::new();
        handle
            .send(AppCommand::LoadComposerDraft {
                window_id,
                conversation_id: Some(conversation_id),
                request_seq,
                take_new_chat_draft: false,
            })
            .unwrap();
        let text = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ComposerDraftLoaded {
                window_id: id,
                draft,
                ..
            } if id == window_id => Some(draft.text),
            _ => None,
        })
        .await;
        assert_eq!(text, "And checkpoints?");
        handle
            .send(AppCommand::SaveComposerDraft {
                window_id,
                conversation_id: Some(conversation_id),
                text: if request_seq == 1 {
                    text
                } else {
                    String::new()
                },
                attachments: None,
                includes_loaded: true,
                closing: true,
            })
            .unwrap();
    }

    tokio::time::timeout(Duration::from_secs(3), async {
        while !store
            .composer_draft(Some(conversation_id))
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a draft that a composer holds must be forgotten");
    handle.shutdown();
}

#[tokio::test]
async fn failed_quick_ask_promotion_names_the_conversation_it_could_not_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&path, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // A conversation with this id exists, so the insert is rejected.
    let existing = shale_core::Conversation::new("Existing");
    let conversation_id = existing.id;
    store
        .save_tree(&shale_core::ConversationTree::new(existing))
        .unwrap();
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: Some(conversation_id),
            prompt: "Explain WAL".into(),
            response: "WAL appends frames".into(),
            reasoning: None,
            response_status: Some(MessageStatus::Complete),
            unsent_draft: Some("And checkpoints?".into()),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let error = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::QuickAskPromotionFailed {
            conversation_id: id,
            error,
        } if id == conversation_id => Some(error),
        _ => None,
    })
    .await;
    assert!(!error.is_empty());
    assert_eq!(
        store.composer_draft(Some(conversation_id)).unwrap(),
        shale_core::UnsentDraft::default(),
        "a failed save must store nothing, the draft included"
    );
    handle.shutdown();
}

/// Issue #464: "Continue in chat" must keep talking to the winning model and endpoint,
/// not to whichever model is globally active.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promoted_arena_winner_answers_the_next_message() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(2_000.0, 1, 8))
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

    // Two custom endpoints: only the first one works. The second is saved last, so an
    // unpinned request would be routed to it.
    let mut winner = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    winner.display_name = "A winner".into();
    winner.base_url = mock.base_url_v1();
    winner.enabled = true;
    let mut other = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    other.display_name = "B other".into();
    other.base_url = "http://127.0.0.1:9/v1".into();
    other.enabled = true;
    let mut ui = shale_ui::ShaleUiState::default();
    for config in [&winner, &other] {
        handle
            .send(AppCommand::SaveProviderConfig {
                config: config.clone(),
            })
            .unwrap();
        let updated = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ProvidersUpdated { ref providers, .. }
                if providers.iter().any(|p| p.id == config.id) =>
            {
                Some(ev)
            }
            _ => None,
        })
        .await;
        ui.apply_core_event(updated);
    }
    ui.select_model(ProviderKind::Anthropic, "globally-active-model");

    let model_id = MOCK_ARENA_MODELS[0].0;
    handle
        .send(AppCommand::RunArena {
            window_id: WindowId::new(),
            prompt: "Compare".into(),
            targets: vec![
                ArenaTarget::new(
                    ProviderKind::OpenAiCompatible,
                    model_id,
                    ModelParams::default(),
                )
                .with_provider_id(winner.id),
            ],
        })
        .unwrap();
    let session = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session),
        _ => None,
    })
    .await;
    let column = &session.columns[0];
    assert_eq!(column.provider_id, Some(winner.id));

    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: None,
            prompt: session.prompt.clone(),
            response: "Winning answer".into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: column.provider_id,
            provider: column.provider_kind,
            model_id: column.model_id.clone(),
            model_chosen: true,
            preset_id: shale_core::ActivePreset::None,
            params: ModelParams {
                system_prompt: Some("Prompt of the comparison".into()),
                ..ModelParams::default()
            },
            usage: None,
            latency: None,
            pricing: None,
        })
        .unwrap();
    let tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    let conversation_id = tree.conversation().id;
    let parent_id = tree.conversation().active_leaf;
    ui.apply_core_event(CoreEvent::ConversationLoaded { tree });
    assert_eq!(ui.active_provider_id, Some(winner.id));
    assert_eq!(ui.active_model_id, model_id);
    assert_eq!(
        ui.model_params.system_prompt.as_deref(),
        Some("Prompt of the comparison")
    );

    // Exactly what the composer sends for a follow-up.
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::None,
            conversation_id,
            parent_id,
            content: "Follow-up".into(),
            attachments: Vec::new(),
            provider_id: ui.active_provider_id,
            provider: ui.active_provider,
            model_id: ui.active_model_id.clone(),
            params: ui.model_params.clone(),
            use_knowledge: false,
        })
        .unwrap();
    let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            status,
            ..
        } if id == conversation_id => Some(status),
        CoreEvent::StreamError { error, .. } => panic!("follow-up was misrouted: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(status, MessageStatus::Complete);
    let recorded = store.get_conversation(conversation_id).unwrap();
    assert_eq!(
        recorded.model_params.as_ref(),
        Some(&ui.model_params),
        "a turn records the parameters it used"
    );
    let bound = shale_core::ModelBinding {
        provider_id: Some(winner.id),
        provider: ProviderKind::OpenAiCompatible,
        model_id: model_id.into(),
        endpoint: Some(shale_core::EndpointClass::Local),
        scanned_url: None,
        chosen_by_user: true,
    };
    assert_eq!(recorded.model_binding.as_ref(), Some(&bound));

    // The card is removed: nothing is sent or stored, and the chat still names that card.
    handle
        .send(AppCommand::DeleteProviderConfig {
            provider_id: winner.id,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().all(|p| p.id != winner.id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::None,
            conversation_id,
            parent_id: None,
            content: "Private".into(),
            attachments: Vec::new(),
            provider_id: bound.provider_id,
            provider: bound.provider,
            model_id: bound.model_id.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::SendRejected { conversation_id: id } if id == conversation_id)
            .then_some(())
    })
    .await;
    assert_eq!(store.get_conversation(conversation_id).unwrap(), recorded);

    // Back again, now at a hosted address. A chat that ran locally is still marked as such.
    winner.base_url = "https://api.example.invalid/v1".into();
    store.upsert_provider_config(&winner).unwrap();
    handle
        .send(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id: None,
            model: bound.clone(),
            params: ModelParams::default(),
        })
        .unwrap();
    let updated = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation } => Some(conversation),
        _ => None,
    })
    .await;
    assert_eq!(updated.model_binding, Some(bound));

    // Two endpoints again, so that a missing ID is unclear.
    let mut third = other.clone();
    third.id = shale_core::ProviderId::new();
    store.upsert_provider_config(&third).unwrap();

    // The user then picks another model: the binding follows and survives a reload.
    let model = shale_core::ModelBinding {
        provider_id: None,
        provider: ProviderKind::OpenAiCompatible,
        model_id: "picked-later".into(),
        endpoint: None,
        scanned_url: None,
        chosen_by_user: true,
    };
    handle
        .send(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id: None,
            model,
            params: ModelParams::default(),
        })
        .unwrap();
    handle
        .send(AppCommand::SelectConversation { conversation_id })
        .unwrap();
    let reloaded = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(
        reloaded.conversation(),
        &store.get_conversation(conversation_id).unwrap()
    );
    let binding = reloaded
        .conversation()
        .model_binding
        .clone()
        .expect("binding");
    assert_eq!(binding.model_id, "picked-later");
    assert_eq!(
        binding.provider_id,
        Some(shale_core::ProviderId::UNRESOLVED),
        "with two endpoints, a choice without a card is saved as undecided, never guessed"
    );

    handle.shutdown();
    mock.shutdown().await;
}

/// Quick Ask runs with the parameters of the window that asked, not with those of the preset that
/// was chosen last in any window. That also holds when its question is opened as a chat before
/// there is an answer.
#[tokio::test]
async fn quick_ask_uses_the_parameters_of_its_own_window() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // Replies to every request and passes its JSON body on.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (body_tx, mut bodies) = mpsc::unbounded_channel::<serde_json::Value>();
    let mock_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body_tx = body_tx.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    match socket.read(&mut chunk).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                    // The body is complete as soon as it parses.
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                        && let Ok(body) = serde_json::from_slice(&request[end + 4..])
                    {
                        let _ = body_tx.send(body);
                        break;
                    }
                }
                let sse = concat!(
                    r#"data: {"id":"1","object":"chat.completion.chunk","choices":[{"index":0,"#,
                    r#""delta":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}]}"#,
                    "\n\ndata: [DONE]\n\n"
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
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
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;

    // Another window chooses a preset.
    let chosen_elsewhere = shale_core::builtin_presets()[1].id;
    handle
        .send(AppCommand::SelectPreset {
            preset_id: chosen_elsewhere,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::PresetsUpdated {
            active_preset_id, ..
        } if active_preset_id == Some(chosen_elsewhere) => Some(()),
        _ => None,
    })
    .await;

    let params = ModelParams {
        system_prompt: Some("Prompt of this window".into()),
        ..ModelParams::default()
    };
    let run = AppCommand::RunQuickAsk {
        window_id: WindowId::new(),
        request_id: 1,
        prompt: "Question".into(),
        provider_id: None,
        provider: ProviderKind::OpenAiCompatible,
        model_id: "gpt-4.1".into(),
        params: params.clone(),
    };
    let open_as_chat = AppCommand::PromoteQuickAsk {
        model_chosen: false,
        pricing: None,
        provider_id: None,
        window_id: WindowId::new(),
        reasoning: None,
        response_status: None,
        unsent_draft: None,
        conversation_id: None,
        prompt: "Question".into(),
        response: String::new(),
        provider: ProviderKind::OpenAiCompatible,
        model_id: "gpt-4.1".into(),
        params,
        usage: None,
        latency: None,
        preset_id: shale_core::ActivePreset::None,
    };
    for command in [run, open_as_chat] {
        let label = format!("{command:?}");
        handle.send(command).unwrap();
        let body = tokio::time::timeout(Duration::from_secs(10), bodies.recv())
            .await
            .expect("request sent")
            .expect("mock server is running");
        assert_eq!(
            body["messages"][0]["content"], "Prompt of this window",
            "{label}: {body}"
        );
    }

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn quick_ask_reasoning_stream_promotes_reasoning_and_provider_instance() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn spawn_reasoning_mock() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            loop {
                if let Some(head_len) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&received[..head_len]);
                    let body_len = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, len)| len.trim().parse().unwrap_or(0));
                    if received.len() >= head_len + 4 + body_len {
                        break;
                    }
                }
                if socket.read_buf(&mut received).await.unwrap_or(0) == 0 {
                    break;
                }
            }
            let chunk1 = serde_json::json!({
                "choices": [{ "index": 0, "delta": { "reasoning_content": "First, compare WAL and rollback. " } }]
            });
            let chunk2 = serde_json::json!({
                "choices": [{ "index": 0, "delta": { "reasoning_content": "WAL allows concurrent readers." } }]
            });
            let chunk3 = serde_json::json!({
                "choices": [{ "index": 0, "delta": { "content": "Readers do not block writers." } }]
            });
            let finish = serde_json::json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                "usage": {
                    "prompt_tokens": 12,
                    "completion_tokens": 24,
                    "completion_tokens_details": { "reasoning_tokens": 14 }
                }
            });
            let body = format!(
                "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: {finish}\n\ndata: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        (format!("http://{addr}/v1"), task)
    }

    let (second_url, mock_task) = spawn_reasoning_mock().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Configure two distinct OpenAI-compatible endpoints; only the second serves reasoning.
    let mut first = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    first.display_name = "First Endpoint".into();
    first.base_url = "http://127.0.0.1:9/v1".into();
    first.enabled = true;
    let first_id = first.id;

    let mut second = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    second.display_name = "Second Reasoning Endpoint".into();
    second.base_url = second_url;
    second.enabled = true;
    let second_id = second.id;

    for cfg in [first, second] {
        handle
            .send(AppCommand::SaveProviderConfig { config: cfg })
            .unwrap();
    }
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == first_id)
                && providers.iter().any(|p| p.id == second_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let mut ui = shale_ui::ShaleUiState::default();
    ui.quick_ask.answered_prompt = Some("Explain SQLite WAL".into());
    ui.quick_ask.active_request_id = Some(1);
    ui.quick_ask.is_streaming = true;

    handle
        .send(AppCommand::RunQuickAsk {
            window_id: ui.window_id,
            request_id: 1,
            prompt: "Explain SQLite WAL".into(),
            provider_id: Some(second_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "deepseek-r1".into(),
            params: ModelParams::default(),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(10), |ev| {
        let done = matches!(
            &ev,
            CoreEvent::QuickAskCompleted {
                status: MessageStatus::Complete,
                ..
            }
        );
        let err = match &ev {
            CoreEvent::QuickAskError { error, .. } => Some(error.clone()),
            _ => None,
        };
        if let Some(error) = err {
            panic!("unexpected Quick Ask error: {error}");
        }
        let _ = ui.apply_core_event(ev);
        done.then_some(())
    })
    .await;

    assert_eq!(
        ui.quick_ask.visible_reasoning(),
        Some("First, compare WAL and rollback. WAL allows concurrent readers.")
    );
    assert_eq!(ui.quick_ask.response, "Readers do not block writers.");

    let promoted_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: ui.window_id,
            conversation_id: Some(promoted_id),
            prompt: "Explain SQLite WAL".into(),
            response: ui.quick_ask.response.clone(),
            reasoning: ui.quick_ask.visible_reasoning().map(str::to_owned),
            response_status: Some(MessageStatus::Complete),
            unsent_draft: None,
            provider_id: Some(second_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "deepseek-r1".into(),
            model_chosen: true,
            params: ModelParams::default(),
            usage: ui.quick_ask.usage,
            latency: ui.quick_ask.latency,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let loaded = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == promoted_id => {
            Some(*tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        loaded
            .conversation()
            .model_binding
            .as_ref()
            .unwrap()
            .provider_id,
        Some(second_id)
    );
    assert_eq!(
        loaded.current_active_path()[1].reasoning.as_deref(),
        Some("First, compare WAL and rollback. WAL allows concurrent readers.")
    );

    let stored = store.load_tree(promoted_id).unwrap();
    assert_eq!(
        stored
            .conversation()
            .model_binding
            .as_ref()
            .unwrap()
            .provider_id,
        Some(second_id)
    );
    assert_eq!(
        stored.current_active_path()[1].reasoning.as_deref(),
        Some("First, compare WAL and rollback. WAL allows concurrent readers.")
    );

    // Blank reasoning strings are normalized away instead of persisting empty disclosures.
    let blank_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: ui.window_id,
            conversation_id: Some(blank_id),
            prompt: "No thoughts".into(),
            response: "Direct answer.".into(),
            reasoning: Some("   \n\t ".into()),
            response_status: Some(MessageStatus::Complete),
            unsent_draft: None,
            provider_id: Some(second_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "deepseek-r1".into(),
            model_chosen: true,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == blank_id => Some(()),
        _ => None,
    })
    .await;
    let stored_blank = store.load_tree(blank_id).unwrap();
    assert_eq!(stored_blank.current_active_path()[1].reasoning, None);

    handle.shutdown_and_wait().await;
    mock_task.abort();
}
