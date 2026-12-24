use super::helpers::*;
use super::*;

#[tokio::test]
async fn multi_window_broadcast_delivers_events_to_multiple_subscribers_and_handles_close() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let seeded = shale_core::Conversation::new("Initial Thread");
    store.create_conversation(&seeded).unwrap();

    let (handle, mut primary_rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );

    // Subscribe two independent window consumers to the single shared ShaleEngine.
    let mut win1_rx = handle.subscribe();
    let mut win2_rx = handle.subscribe();

    wait_bootstrap(&mut primary_rx).await;

    // Trigger SyncWindowState (as a newly opened window does) and verify BOTH subscribers
    // receive ConversationsLoaded with the seeded conversation.
    handle.send(AppCommand::SyncWindowState).unwrap();

    async fn wait_broadcast<F, T>(
        rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
        timeout: Duration,
        mut pred: F,
    ) -> T
    where
        F: FnMut(CoreEvent) -> Option<T>,
    {
        tokio::time::timeout(timeout, async {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if let Some(val) = pred(ev) {
                            return val;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("broadcast channel closed unexpectedly")
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for broadcast CoreEvent")
    }

    let w1_loaded = wait_broadcast(&mut win1_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { conversations, .. }
            if conversations.iter().any(|c| c.id == seeded.id) =>
        {
            Some(conversations.len())
        }
        _ => None,
    })
    .await;
    let w2_loaded = wait_broadcast(&mut win2_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { conversations, .. }
            if conversations.iter().any(|c| c.id == seeded.id) =>
        {
            Some(conversations.len())
        }
        _ => None,
    })
    .await;
    assert_eq!(w1_loaded, 1);
    assert_eq!(w2_loaded, 1);

    // Rename the conversation and confirm BOTH windows receive ConversationUpdated.
    handle
        .send(AppCommand::RenameConversation {
            conversation_id: seeded.id,
            title: "Renamed Across Windows".into(),
        })
        .unwrap();

    let w1_title = wait_broadcast(&mut win1_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.id == seeded.id && conversation.title == "Renamed Across Windows" =>
        {
            Some(conversation.title)
        }
        _ => None,
    })
    .await;
    let w2_title = wait_broadcast(&mut win2_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.id == seeded.id && conversation.title == "Renamed Across Windows" =>
        {
            Some(conversation.title)
        }
        _ => None,
    })
    .await;
    assert_eq!(w1_title, "Renamed Across Windows");
    assert_eq!(w2_title, "Renamed Across Windows");

    // Closing Window 1 (dropping its receiver) must NOT disrupt Window 2 or block shutdown.
    drop(win1_rx);

    handle
        .send(AppCommand::RenameConversation {
            conversation_id: seeded.id,
            title: "Still Syncing After Close".into(),
        })
        .unwrap();

    let w2_after_close = wait_broadcast(&mut win2_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.id == seeded.id
                && conversation.title == "Still Syncing After Close" =>
        {
            Some(conversation.title)
        }
        _ => None,
    })
    .await;
    assert_eq!(w2_after_close, "Still Syncing After Close");

    drop(win2_rx);
    tokio::time::timeout(Duration::from_secs(3), handle.shutdown_and_wait())
        .await
        .expect("engine shutdown must not block after closing subscribers");
}

#[tokio::test]
async fn sync_window_state_emits_full_workspace_snapshot_and_survives_primary_close() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let seeded = shale_core::Conversation::new("Snapshot Thread");
    store.create_conversation(&seeded).unwrap();

    let (handle, mut primary_rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut primary_rx).await;

    // Subscribe a secondary window, then drop the primary mpsc receiver (simulating
    // primary window close while a secondary window remains open).
    let mut secondary_rx = handle.subscribe();
    drop(primary_rx);

    handle.send(AppCommand::SyncWindowState).unwrap();

    let mut got_conversations = false;
    let mut got_preferences = false;
    let mut got_presets = false;
    let mut got_providers = false;
    let mut got_models = false;
    let mut got_knowledge = false;
    let mut got_mcp = false;
    let mut got_cost = false;

    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_conversations
            && got_preferences
            && got_presets
            && got_providers
            && got_models
            && got_knowledge
            && got_mcp
            && got_cost)
        {
            match secondary_rx.recv().await {
                Ok(CoreEvent::ConversationsLoaded { conversations, .. }) => {
                    assert!(conversations.iter().any(|c| c.id == seeded.id));
                    got_conversations = true;
                }
                Ok(CoreEvent::PreferencesLoaded { .. }) => got_preferences = true,
                Ok(CoreEvent::PresetsUpdated { .. }) => got_presets = true,
                Ok(CoreEvent::ProvidersUpdated { .. }) => got_providers = true,
                Ok(CoreEvent::ModelsUpdated { .. }) => got_models = true,
                Ok(CoreEvent::KnowledgeFoldersUpdated { .. }) => got_knowledge = true,
                Ok(CoreEvent::McpServersUpdated { .. }) => got_mcp = true,
                Ok(CoreEvent::CostSummaryUpdated { .. }) => got_cost = true,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("secondary broadcast channel closed unexpectedly")
                }
            }
        }
    })
    .await
    .expect("SyncWindowState must hydrate full workspace snapshot on secondary window");

    drop(secondary_rx);
    tokio::time::timeout(Duration::from_secs(3), handle.shutdown_and_wait())
        .await
        .expect("engine shutdown must succeed");
}

#[tokio::test]
async fn concurrent_create_conversation_correlates_request_ids_across_windows_in_both_orders() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());

    let (handle, mut primary_rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    let mut win1_rx = handle.subscribe();
    let mut win2_rx = handle.subscribe();
    wait_bootstrap(&mut primary_rx).await;

    let req_a = shale_ui::next_create_conversation_request_id();
    let req_b = shale_ui::next_create_conversation_request_id();
    assert_ne!(req_a, req_b);

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Window A Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: Some(req_a),
        })
        .unwrap();
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Window B Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: Some(req_b),
        })
        .unwrap();

    async fn collect_two_creates(
        rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
        req_a: u64,
        req_b: u64,
    ) -> (CoreEvent, CoreEvent) {
        let mut ev_a = None;
        let mut ev_b = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while ev_a.is_none() || ev_b.is_none() {
                match rx.recv().await {
                    Ok(ev @ CoreEvent::ConversationCreated { request_id, .. })
                        if request_id == Some(req_a) =>
                    {
                        ev_a = Some(ev);
                    }
                    Ok(ev @ CoreEvent::ConversationCreated { request_id, .. })
                        if request_id == Some(req_b) =>
                    {
                        ev_b = Some(ev);
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("broadcast closed unexpectedly")
                    }
                }
            }
        })
        .await
        .expect("both correlated ConversationCreated events must arrive");
        (ev_a.unwrap(), ev_b.unwrap())
    }

    let (w1_ev_a, w1_ev_b) = collect_two_creates(&mut win1_rx, req_a, req_b).await;
    let (w2_ev_a, w2_ev_b) = collect_two_creates(&mut win2_rx, req_a, req_b).await;

    let conv_a_id = match &w1_ev_a {
        CoreEvent::ConversationCreated { tree, .. } => tree.conversation().id,
        _ => unreachable!(),
    };
    let conv_b_id = match &w1_ev_b {
        CoreEvent::ConversationCreated { tree, .. } => tree.conversation().id,
        _ => unreachable!(),
    };
    assert_ne!(conv_a_id, conv_b_id);
    assert_eq!(w1_ev_a, w2_ev_a);
    assert_eq!(w1_ev_b, w2_ev_b);

    let att_a = shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        kind: shale_core::AttachmentKind::TextSnippet,
        name: "a.txt".into(),
        mime_type: "text/plain".into(),
        size_bytes: 5,
        path: None,
        data_base64: Some(shale_core::encode_base64(b"alpha")),
    };
    let att_b = shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        kind: shale_core::AttachmentKind::TextSnippet,
        name: "b.txt".into(),
        mime_type: "text/plain".into(),
        size_bytes: 4,
        path: None,
        data_base64: Some(shale_core::encode_base64(b"beta")),
    };

    // Replay real broadcast events into two independent window states in both orders.
    for deliver_b_first in [false, true] {
        let mut ui_a = shale_ui::ShaleUiState::default();
        ui_a.multi_window_scoped = true;
        ui_a.pending_create_request_id = Some(req_a);
        ui_a.pending_sends = vec![shale_ui::PendingSend {
            request_id: req_a,
            content: "Prompt A".into(),
            attachments: vec![att_a.clone()],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            knowledge_overrides: std::collections::HashMap::new(),
        }];
        let mut ui_b = shale_ui::ShaleUiState::default();
        ui_b.multi_window_scoped = true;
        ui_b.pending_create_request_id = Some(req_b);
        ui_b.pending_sends = vec![shale_ui::PendingSend {
            request_id: req_b,
            content: "Prompt B".into(),
            attachments: vec![att_b.clone()],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            knowledge_overrides: std::collections::HashMap::new(),
        }];

        let ordered = if deliver_b_first {
            vec![w1_ev_b.clone(), w1_ev_a.clone()]
        } else {
            vec![w1_ev_a.clone(), w1_ev_b.clone()]
        };

        let mut flushes_a = Vec::new();
        let mut flushes_b = Vec::new();
        for ev in ordered {
            if let Some(d) = ui_a.apply_core_event(ev.clone()).flush_pending_send {
                flushes_a.push(d);
            }
            if let Some(d) = ui_b.apply_core_event(ev).flush_pending_send {
                flushes_b.push(d);
            }
        }

        assert_eq!(flushes_a.len(), 1);
        assert_eq!(flushes_a[0].conversation_id, conv_a_id);
        assert_eq!(flushes_a[0].parent_id, None);
        assert_eq!(flushes_a[0].pending.content, "Prompt A");
        assert_eq!(flushes_a[0].pending.attachments, vec![att_a.clone()]);

        assert_eq!(flushes_b.len(), 1);
        assert_eq!(flushes_b[0].conversation_id, conv_b_id);
        assert_eq!(flushes_b[0].parent_id, None);
        assert_eq!(flushes_b[0].pending.content, "Prompt B");
        assert_eq!(flushes_b[0].pending.attachments, vec![att_b.clone()]);
    }

    drop(win1_rx);
    drop(win2_rx);
    tokio::time::timeout(Duration::from_secs(3), handle.shutdown_and_wait())
        .await
        .expect("engine shutdown must succeed");
}

#[tokio::test]
async fn failed_create_conversation_emits_correlated_failure_and_unrelated_load_never_flushes_draft()
 {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());

    let existing = shale_core::Conversation::new("Existing Thread");
    let existing_id = existing.id;
    store.create_conversation(&existing).unwrap();
    let existing_msg = shale_core::Message::user(existing_id, None, "Existing message");
    store.insert_message(&existing_msg).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let req_fail = shale_ui::next_create_conversation_request_id();
    let req_other = shale_ui::next_create_conversation_request_id();
    let att = shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        kind: shale_core::AttachmentKind::TextSnippet,
        name: "draft.txt".into(),
        mime_type: "text/plain".into(),
        size_bytes: 12,
        path: None,
        data_base64: Some(shale_core::encode_base64(b"saved draft!")),
    };

    let mut ui = shale_ui::ShaleUiState::default();
    ui.multi_window_scoped = true;
    ui.pending_create_request_id = Some(req_fail);
    ui.pending_sends = vec![shale_ui::PendingSend {
        request_id: req_fail,
        content: "Draft surviving failed create".into(),
        attachments: vec![att.clone()],
        provider_id: None,
        provider: ProviderKind::OpenAiCompatible,
        model_id: "gpt-4.1".into(),
        params: ModelParams::default(),
        use_knowledge: false,
        knowledge_overrides: std::collections::HashMap::new(),
    }];

    // Referencing a nonexistent FolderId triggers a real SQLite foreign-key failure.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Will Fail".into()),
            folder_id: Some(shale_core::FolderId::new()),
            preset_id: None,
            request_id: Some(req_fail),
        })
        .unwrap();

    let failure_event = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        ev @ CoreEvent::ConversationCreateFailed { request_id, .. }
            if request_id == Some(req_fail) =>
        {
            Some(ev)
        }
        CoreEvent::ConversationCreated { request_id, .. } if request_id == Some(req_fail) => {
            panic!("invalid folder_id create unexpectedly succeeded");
        }
        _ => None,
    })
    .await;

    let fail_effect = ui.apply_core_event(failure_event);
    assert!(fail_effect.flush_pending_send.is_none());
    assert_eq!(fail_effect.restore_failed_send, Some(req_fail));
    assert_eq!(ui.failed_sends.len(), 1);
    assert_eq!(ui.failed_sends[0].content, "Draft surviving failed create");
    assert_eq!(ui.failed_sends[0].attachments, vec![att.clone()]);
    assert!(ui.pending_sends.is_empty());
    assert!(ui.pending_create_request_id.is_none());

    // Now perform an unrelated SelectConversation AND an unrelated CreateConversation.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: existing_id,
        })
        .unwrap();
    let loaded_event = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == existing_id => {
            Some(CoreEvent::ConversationLoaded { tree })
        }
        _ => None,
    })
    .await;

    ui.pending_conversation_id = Some(existing_id);
    let load_effect = ui.apply_core_event(loaded_event);
    assert!(load_effect.flush_pending_send.is_none());
    assert_eq!(ui.active_conversation_id(), Some(existing_id));

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Other Window New Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: Some(req_other),
        })
        .unwrap();
    let other_created = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        ev @ CoreEvent::ConversationCreated { request_id, .. } if request_id == Some(req_other) => {
            Some(ev)
        }
        _ => None,
    })
    .await;

    let other_effect = ui.apply_core_event(other_created);
    assert!(other_effect.flush_pending_send.is_none());
    assert_eq!(ui.active_conversation_id(), Some(existing_id));
    assert!(ui.composer_attachments.is_empty());
    assert_eq!(ui.failed_sends[0].attachments, vec![att]);

    tokio::time::timeout(Duration::from_secs(3), handle.shutdown_and_wait())
        .await
        .expect("engine shutdown must succeed");
}
