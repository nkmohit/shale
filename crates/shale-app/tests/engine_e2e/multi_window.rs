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
