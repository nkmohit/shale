use super::*;

#[tokio::test]
async fn rapid_search_conversations_never_emits_stale_out_of_order_results() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

    // Seed 150 conversations with broad term "rust" so prefix search does real FTS5 work,
    // plus one unique needle conversation.
    for i in 0..150 {
        let conv = Conversation::new(format!("Rust Thread #{i}"));
        let cid = conv.id;
        store.create_conversation(&conv).expect("create conv");
        let msg = Message::user(
            cid,
            None,
            format!(
                "rust runtime async scheduler performance benchmark iteration {i} with tokio channels"
            ),
        );
        store.insert_message(&msg).expect("insert msg");
    }
    let needle_conv = Conversation::new("Needle Thread");
    let needle_cid = needle_conv.id;
    store
        .create_conversation(&needle_conv)
        .expect("create needle conv");
    store
        .insert_message(&Message::user(
            needle_cid,
            None,
            "zxq_unique_needle_36 exact search target".to_owned(),
        ))
        .expect("insert needle msg");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;

    let mut ui = ShaleUiState::default();

    // Fire 10 bursts of rapid keystroke queries ending in the unique needle.
    let burst = [
        "r",
        "ru",
        "rus",
        "rust",
        "rust ",
        "rust a",
        "rust as",
        "rust async",
        "runtime",
        "benchmark",
        "tokio",
        "zxq_unique_needle_36",
    ];
    for round in 0..5 {
        for q in &burst {
            handle
                .send(ui.begin_global_search((*q).to_owned(), 50))
                .expect("send search");
        }

        let mut received_queries = Vec::new();
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            if let CoreEvent::SearchResults {
                ref query,
                ref hits,
                ..
            } = ev
            {
                received_queries.push(query.clone());
                let is_final = query == "zxq_unique_needle_36";
                let hit_count = hits.len();
                ui.apply_core_event(ev);
                if is_final {
                    assert_eq!(hit_count, 1, "unique needle must match exactly 1 hit");
                    return Some(());
                }
            } else {
                ui.apply_core_event(ev);
            }
            None
        })
        .await;

        // Wait briefly to confirm NO stale prefix query arrives AFTER the final query.
        let grace = tokio::time::sleep(Duration::from_millis(80));
        tokio::pin!(grace);
        loop {
            tokio::select! {
                _ = &mut grace => break,
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else { break };
                    if let CoreEvent::SearchResults { ref query, .. } = ev {
                        panic!(
                            "round {round}: stale SearchResults({query:?}) arrived AFTER latest query (received so far: {received_queries:?})"
                        );
                    }
                    ui.apply_core_event(ev);
                }
            }
        }

        assert_eq!(ui.search_query, "zxq_unique_needle_36");
        assert_eq!(ui.search_hits.len(), 1);
        assert_eq!(ui.search_hits[0].conversation_id, needle_cid);
    }

    handle.shutdown();
}

#[tokio::test]
async fn blocking_keychain_io_never_stalls_stop_generation_or_search() {
    let gate = Arc::new(Notify::new());
    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Slow stream running...",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: "Should be cancelled",
                reasoning: None,
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let (blocking_secrets, set_entered, release_keychain) = BlockingSecretStore::new();
    let secrets: Arc<dyn SecretStore> = blocking_secrets;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let conv = Conversation::new("Unblocked Stop Test");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");
    store
        .insert_message(&Message::user(
            conv_id,
            None,
            "searchable_while_keychain_blocked".to_owned(),
        ))
        .expect("insert searchable msg");

    // Start slow streaming turn.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Start slow stream".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send");

    let msg_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Slow stream") => Some(message_id),
        _ => None,
    })
    .await;

    // Trigger a SaveApiKey that blocks indefinitely inside OS keychain `set()`.
    let entered_waiter = set_entered.notified();
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            account: ProviderKind::OpenAiCompatible
                .default_keychain_account()
                .to_owned(),
            api_key: SecretKey::new("sk-test-blocking-keychain-36"),
        })
        .expect("send SaveApiKey");
    tokio::time::timeout(Duration::from_secs(3), entered_waiter)
        .await
        .expect("SaveApiKey should enter blocking secret store");

    // While SaveApiKey is COMPLETELY BLOCKED, StopGeneration must still cancel promptly!
    let stop_started = Instant::now();
    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .expect("send StopGeneration");

    recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == msg_id => Some(()),
        _ => None,
    })
    .await;
    assert!(
        stop_started.elapsed() < Duration::from_secs(1),
        "StopGeneration must not be stalled by blocked SaveApiKey (took {:?})",
        stop_started.elapsed()
    );

    // SearchConversations must ALSO remain completely responsive while SaveApiKey is blocked!
    handle
        .send(AppCommand::SearchConversations {
            window_id: shale_core::WindowId::new(),
            request_seq: 1,
            query: "searchable_while_keychain_blocked".into(),
            limit: 10,
            role: None,
            has_code: false,
            sort: shale_core::SearchSort::Relevance,
            group_by_conversation: false,
            offset: 0,
            archived: shale_core::SearchArchivedScope::Exclude,
            tag: None,
            folder_id: None,
        })
        .expect("send search");
    let hits = recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::SearchResults { query, hits, .. }
            if query == "searchable_while_keychain_blocked" =>
        {
            Some(hits)
        }
        _ => None,
    })
    .await;
    assert_eq!(hits.len(), 1);

    // Release the blocked keychain and confirm SaveApiKey completes cleanly.
    {
        let (lock, cvar) = &*release_keychain;
        let mut released = lock.lock().expect("lock");
        *released = true;
        cvar.notify_all();
    }
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "API Key Saved" => Some(()),
        _ => None,
    })
    .await;

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn sqlite_persistence_errors_are_surfaced_instead_of_silently_swallowed() {
    // 1. Corrupt persisted theme settings JSON so handle_import_zed_theme fails on SQLite read/write.
    let gate = Arc::new(Notify::new());
    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Hello before DB fault",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: " final",
                reasoning: None,
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    store
        .set_setting("ui.imported_themes_json", "{corrupt-json-not-an-array")
        .expect("inject corrupt setting");

    let valid_zed_theme = r##"{
        "name": "Fault Test",
        "themes": [{
            "name": "Fault Dark",
            "appearance": "dark",
            "style": {
                "background": "#111111",
                "surface.background": "#222222",
                "text": "#eeeeee",
                "text.accent": "#00aaff"
            }
        }]
    }"##;

    handle
        .send(AppCommand::ImportZedTheme {
            json: valid_zed_theme.into(),
        })
        .expect("send ImportZedTheme");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ThemesImported { .. } => {
            panic!("ThemesImported must NOT be emitted when SQLite theme persistence fails");
        }
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Theme Imported" => {
            panic!("green Theme Imported success toast must NOT be emitted when persistence fails");
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            ..
        } if title == "Theme Import Failed" => Some(()),
        _ => None,
    })
    .await;

    // 2. Simulate unexpected SQLite persistence failure during stream completion
    //    (remove row directly from SQLite bypassing AppCommand::DeleteConversation).
    let conv = Conversation::new("DB Fault Stream");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Trigger stream persistence error".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Hello before DB fault") => Some(()),
        _ => None,
    })
    .await;

    // Delete underlying DB row directly (not via engine DeleteConversation) so final
    // `store.update_message` fails with StoreError::NotFound on a non-deleted conversation.
    store
        .delete_conversation(conv_id)
        .expect("remove row directly");
    gate.notify_one();

    let mut saw_storage_error = false;
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            ..
        } if title == "Storage Error" => {
            saw_storage_error = true;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;

    assert!(
        saw_storage_error,
        "stream completion SQLite persistence failure must surface NotificationLevel::Error"
    );

    handle.shutdown();
    server_task.abort();
}
