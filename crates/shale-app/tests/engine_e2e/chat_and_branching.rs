use super::helpers::*;
use super::*;

#[tokio::test]
async fn send_message_streams_coalesced_deltas_and_persists_to_sqlite() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 32))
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
            title: None,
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

    let model = MOCK_ARENA_MODELS[0].0.to_owned();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Explain Rust borrow checking in three sentences.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let mut streamed = String::new();
    let mut delta_events = 0usize;
    let (msg_id, usage, latency) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_id => {
            delta_events += 1;
            streamed.push_str(&text_delta);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage,
            latency,
            pricing: _,
            status,
        } if conversation_id == conv_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some((message_id, usage, latency))
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let expected: String = expected_response_tokens(&model, 32, DEFAULT_SEED).concat();
    assert_eq!(streamed, expected, "zero tokens dropped");
    assert!(delta_events >= 1, "expected at least one coalesced delta");
    assert!(usage.is_some(), "expected token usage from mock server");
    assert!(latency.is_some(), "expected latency metrics");

    // Verify persistence + auto-titling in SQLite
    let loaded = store.load_tree(conv_id).unwrap();
    assert_eq!(loaded.len(), 2);
    assert!(
        loaded
            .conversation()
            .title
            .starts_with("Explain Rust borrow checking"),
        "expected auto-titled conversation, got {:?}",
        loaded.conversation().title
    );
    let persisted_msg = loaded.get(msg_id).unwrap();
    assert_eq!(persisted_msg.content, expected);
    assert_eq!(persisted_msg.status, MessageStatus::Complete);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn edit_and_branch_and_switch_branch_persist_and_navigate() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(800.0, 2, 16))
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
            title: Some("Branching Test".into()),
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

    // Turn 1
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Branch A prompt".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let first_assistant_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let tree_after_t1 = store.load_tree(conv_id).unwrap();
    let u1_id = tree_after_t1.current_active_path()[0].id;

    // Edit u1 non-destructively -> creates sibling Branch B
    handle
        .send(AppCommand::EditAndBranch {
            conversation_id: conv_id,
            target_message_id: u1_id,
            new_content: "Branch B edited prompt".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[1].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let second_assistant_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id != first_assistant_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let tree_after_edit = store.load_tree(conv_id).unwrap();
    assert_eq!(tree_after_edit.len(), 4);
    let u1_b_id = tree_after_edit.current_active_path()[0].id;
    assert_ne!(u1_b_id, u1_id);
    assert_eq!(tree_after_edit.siblings(u1_b_id).1, 2);
    assert_eq!(
        tree_after_edit.conversation().active_leaf,
        Some(second_assistant_id)
    );

    // SwitchBranch -1 from u1_b back to Branch A
    handle
        .send(AppCommand::SwitchBranch {
            conversation_id: conv_id,
            message_id: u1_b_id,
            delta: -1,
        })
        .unwrap();
    let switched_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree }
            if tree.conversation().id == conv_id
                && tree.conversation().active_leaf == Some(first_assistant_id) =>
        {
            Some(tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        switched_tree.current_active_path()[0].content,
        "Branch A prompt"
    );

    // Confirm active_leaf persisted in SQLite
    let reloaded = store.load_tree(conv_id).unwrap();
    assert_eq!(
        reloaded.conversation().active_leaf,
        Some(first_assistant_id)
    );

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn search_conversations_returns_fts5_hits() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let seeded = seed_demo_data(&store).unwrap();
    assert_eq!(seeded, 2);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::SearchConversations {
            window_id: shale_core::WindowId::new(),
            request_seq: 1,
            query: "Q4_K_M Qwen".into(),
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
        .unwrap();

    let hits = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchResults { query, hits, .. } if query == "Q4_K_M Qwen" => Some(hits),
        _ => None,
    })
    .await;

    assert!(!hits.is_empty(), "expected FTS5 hit for seeded message");
    assert!(hits[0].conversation_title.contains("Ollama"));

    handle.shutdown();
}

#[tokio::test]
async fn save_api_key_uses_secret_store_only_and_never_touches_sqlite_file() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("shale_secret_test.db");
    let mock = spawn_mock_server(MockServerConfig::ephemeral(800.0, 2, 8))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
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

    let raw_secret = "sk-shale-e2e-super-secret-token-9876543210";
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            account: ProviderKind::OpenAiCompatible
                .default_keychain_account()
                .to_owned(),
            api_key: SecretKey::new(raw_secret),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAiCompatible) => Some(()),
        _ => None,
    })
    .await;

    // Issue a real request using the stored key
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Secret Test".into()),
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
            content: "Ping with saved key".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    handle.shutdown();
    mock.shutdown().await;

    // Inspect raw SQLite + WAL + SHM bytes on disk: secret MUST NOT appear anywhere.
    for ext in ["", "-wal", "-shm"] {
        let p = if ext.is_empty() {
            db_path.clone()
        } else {
            std::path::PathBuf::from(format!("{}{ext}", db_path.display()))
        };
        if let Ok(bytes) = std::fs::read(&p) {
            let needle = raw_secret.as_bytes();
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle),
                "SECRET LEAKED into {}",
                p.display()
            );
        }
    }
}

#[tokio::test]
async fn import_chatgpt_and_export_markdown_json_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let chatgpt_path = tmp.path().join("conversations.json");
    let md_path = tmp.path().join("exported.md");
    let json_path = tmp.path().join("exported.json");

    // Generate deterministic ChatGPT archive (3 conversations × 6 messages) using shale-bench
    let (exported_convs, _) = export_chatgpt_json(
        SeedConfig {
            seed: DEFAULT_SEED,
            total_messages: 18,
            messages_per_conversation: 6,
            branch_conversation_pct: 50,
        },
        &chatgpt_path,
    )
    .unwrap();
    assert_eq!(exported_convs, 3);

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
        .send(AppCommand::ImportChatGpt {
            source_path: chatgpt_path.to_string_lossy().into_owned(),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "ChatGPT Import Complete" => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("import failed: {message}"),
        _ => None,
    })
    .await;

    let convs = store.list_conversations().unwrap();
    assert_eq!(convs.len(), 3, "expected 3 imported conversations");
    let first_id = convs[0].id;

    // Export Markdown
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: first_id,
            format: ExportFormat::Markdown,
            destination_path: md_path.to_string_lossy().into_owned(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        _ => None,
    })
    .await;

    let md_body = std::fs::read_to_string(&md_path).unwrap();
    assert!(md_body.contains(&convs[0].title));

    // Export JSON and verify roundtrip deserialization into ConversationTree
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: first_id,
            format: ExportFormat::Json,
            destination_path: json_path.to_string_lossy().into_owned(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        _ => None,
    })
    .await;

    let json_body = std::fs::read_to_string(&json_path).unwrap();
    let parsed = shale_store::export::parse_conversation_json(&json_body).unwrap();
    assert_eq!(parsed.conversation().id, first_id);

    handle.shutdown();
}

#[tokio::test]
async fn send_message_with_unpersisted_conversation_id_auto_creates_and_persists() {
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
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    // Issue SendMessage with a phantom ConversationId that was never created in SQLite.
    let phantom_id = shale_core::ConversationId::new();
    let model = MOCK_ARENA_MODELS[0].0.to_owned();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: phantom_id,
            parent_id: None,
            content: "First prompt on a brand new phantom conversation.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let mut saw_in_sidebar = false;
    let msg_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationSummaryUpdated { summary } if summary.id == phantom_id => {
            saw_in_sidebar = true;
            None
        }
        CoreEvent::ConversationsLoaded { .. } => {
            panic!("send_message must emit incremental ConversationSummaryUpdated, not full ConversationsLoaded");
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("unexpected error notification {title}: {message}"),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == phantom_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(message_id)
        }
        _ => None,
    })
    .await;

    assert!(
        saw_in_sidebar,
        "auto-created conversation should appear in ConversationSummaryUpdated"
    );
    let persisted_tree = store
        .load_tree(phantom_id)
        .expect("phantom conversation must be persisted in SQLite");
    assert_eq!(persisted_tree.len(), 2);
    assert!(
        persisted_tree
            .conversation()
            .title
            .starts_with("First prompt on a brand new phantom"),
        "expected derived title, got {:?}",
        persisted_tree.conversation().title
    );
    let persisted_msg = persisted_tree.get(msg_id).unwrap();
    assert_eq!(persisted_msg.status, MessageStatus::Complete);
    let expected: String = expected_response_tokens(&model, 16, DEFAULT_SEED).concat();
    assert_eq!(persisted_msg.content, expected);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn demo_seed_bootstrap_loads_real_sqlite_tree_and_accepts_send_and_branch_switch() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 16))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let seeded = seed_demo_data(&store).unwrap();
    assert_eq!(seeded, 2);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );

    // Bootstrap must emit ConversationLoaded for the real persisted flagship demo tree.
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut initial_tree: Option<Box<shale_core::ConversationTree>> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && initial_tree.is_some()) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ConversationLoaded { tree } => initial_tree = Some(tree),
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not emit initial demo ConversationLoaded");

    let tree = initial_tree.expect("initial demo tree");
    let conv_id = tree.conversation().id;
    assert!(
        tree.conversation().title.contains("Zero-Allocation SSE"),
        "flagship branching demo conversation should load first, got {:?}",
        tree.conversation().title
    );
    // Verify the loaded tree exists in SQLite with the exact same ConversationId.
    assert!(store.conversation_exists(conv_id).unwrap());

    // Find the branched message (siblings > 1) and test SwitchBranch immediately.
    let active_path = tree.current_active_path();
    let branched_msg_id = active_path
        .iter()
        .find(|m| tree.siblings(m.id).1 > 1)
        .expect("demo flagship tree should contain a branched turn")
        .id;
    let original_leaf = tree.conversation().active_leaf;

    handle
        .send(AppCommand::SwitchBranch {
            conversation_id: conv_id,
            message_id: branched_msg_id,
            delta: -1,
        })
        .unwrap();
    let switched = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        CoreEvent::Notification {
            level: NotificationLevel::Warning | NotificationLevel::Error,
            title,
            message,
        } => panic!("branch switch failed ({title}): {message}"),
        _ => None,
    })
    .await;
    assert_ne!(
        switched.conversation().active_leaf,
        original_leaf,
        "SwitchBranch should move active_leaf to sibling branch"
    );

    // Now send a follow-up message directly onto the hydrated demo conversation.
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: switched.conversation().active_leaf,
            content: "Follow-up question on the seeded demo thread.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("send on demo conversation failed ({title}): {message}"),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let reloaded = store.load_tree(conv_id).unwrap();
    assert_eq!(reloaded.len(), tree.len() + 2);

    handle.shutdown();
    mock.shutdown().await;
}

/// Issue #148: a failed generation must persist `MessageStatus::Error` (and the
/// reason) instead of leaving a ghost `streaming` row that bootstrap then
/// rewrites to `cancelled`.
#[tokio::test]
async fn failed_generation_persists_error_status_across_reload() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Missing key".into()),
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
            content: "Hello without a key".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let (message_id, error) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, message, .. } if title == "Storage Error" => {
            panic!("failed generation was not persisted: {message}");
        }
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
            ..
        } if conversation_id == conv_id => Some((message_id, error)),
        _ => None,
    })
    .await;
    assert!(
        error.contains("API key is not configured"),
        "expected a missing-key failure, got {error}"
    );

    let persisted = store.get_message(message_id).unwrap();
    assert_eq!(persisted.status, MessageStatus::Error(error.clone()));
    assert!(persisted.content.is_empty());

    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "Arena column with no API key".into(),
            targets: vec![ArenaTarget {
                provider_id: None,
                provider_kind: ProviderKind::Anthropic,
                model_id: "claude-sonnet-4".into(),
                params: ModelParams::default(),
            }],
        })
        .unwrap();
    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
        CoreEvent::Notification { title, message, .. } if title == "Storage Error" => {
            panic!("initial arena session was not persisted: {message}");
        }
        _ => None,
    })
    .await;
    let arena_status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, message, .. } if title == "Storage Error" => {
            panic!("failed arena column was not persisted: {message}");
        }
        CoreEvent::ArenaColumnFinished {
            session_id: sid,
            column_index: 0,
            status,
            ..
        } if sid == session_id => Some(status),
        _ => None,
    })
    .await;
    assert!(
        matches!(&arena_status, MessageStatus::Error(msg) if msg.contains("API key is not configured")),
        "expected arena auth error, got {arena_status:?}"
    );
    let saved = store.load_arena_session(session_id).unwrap();
    assert_eq!(saved.columns[0].status, arena_status);

    handle.shutdown();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .unwrap();
    let tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(
        tree.get(message_id)
            .expect("failed message reloaded")
            .status,
        MessageStatus::Error(error)
    );
    assert_eq!(
        store.load_arena_session(session_id).unwrap().columns[0].status,
        arena_status
    );

    handle.shutdown();
}

#[tokio::test]
async fn overlapping_global_searches_across_two_windows_complete_independently() {
    use shale_core::{Conversation, Message};
    use shale_ui::ShaleUiState;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    // Seed broad filler threads plus three distinct needles for Window A and Window B.
    for i in 0..40 {
        let conv = Conversation::new(format!("Filler Thread #{i}"));
        let cid = conv.id;
        store.create_conversation(&conv).unwrap();
        store
            .insert_message(&Message::user(
                cid,
                None,
                format!("shared filler rust async conversation body iteration {i}"),
            ))
            .unwrap();
    }

    let seed_needle = |title: &str, body: &str| {
        let conv = Conversation::new(title);
        let cid = conv.id;
        store.create_conversation(&conv).unwrap();
        store
            .insert_message(&Message::user(cid, None, body.to_owned()))
            .unwrap();
        cid
    };
    let alpha1_cid = seed_needle("Alpha One", "alpha_needle_one_339 unique content");
    let alpha2_cid = seed_needle("Alpha Two", "alpha_needle_two_339 final target");
    let beta1_cid = seed_needle("Beta One", "beta_needle_one_339 independent target");

    let (handle, mut rx_primary) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    let mut rx_secondary = handle.subscribe();
    wait_bootstrap(&mut rx_primary).await;
    while rx_secondary.try_recv().is_ok() {}

    let mut win_a = ShaleUiState::default();
    win_a.multi_window_scoped = true;
    let mut win_b = ShaleUiState::default();
    win_b.multi_window_scoped = true;
    let win_a_id = win_a.window_id;
    let win_b_id = win_b.window_id;

    // 1. Overlapping searches from Window A ("alpha") and Window B ("beta") must BOTH complete
    //    without suppressing each other.
    handle
        .send(win_a.begin_global_search("alpha_needle_one_339".into(), 50))
        .unwrap();
    handle
        .send(win_b.begin_global_search("beta_needle_one_339".into(), 50))
        .unwrap();

    let mut got_a1 = false;
    let mut got_b1 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(got_a1 && got_b1) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for overlapping multi-window searches (got_a1={got_a1}, got_b1={got_b1})"
        );
        let ev = tokio::time::timeout(remaining, rx_primary.recv())
            .await
            .expect("timeout")
            .expect("channel open");
        if let CoreEvent::SearchResults {
            window_id,
            request_seq,
            ref query,
            ref hits,
            ..
        } = ev
        {
            if window_id == win_a_id && query == "alpha_needle_one_339" {
                assert_eq!(request_seq, 1);
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].conversation_id, alpha1_cid);
                got_a1 = true;
            } else if window_id == win_b_id && query == "beta_needle_one_339" {
                assert_eq!(request_seq, 1);
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].conversation_id, beta1_cid);
                got_b1 = true;
            }
        }
        win_a.apply_core_event(ev);
    }
    while let Ok(ev) = rx_secondary.try_recv() {
        win_b.apply_core_event(ev);
    }
    assert_eq!(win_a.search_query, "alpha_needle_one_339");
    assert_eq!(win_a.search_hits.len(), 1);
    assert_eq!(win_a.search_hits[0].conversation_id, alpha1_cid);
    assert_eq!(win_b.search_query, "beta_needle_one_339");
    assert_eq!(win_b.search_hits.len(), 1);
    assert_eq!(win_b.search_hits[0].conversation_id, beta1_cid);

    // 2. Interleave A2 (broad), B2 (beta), and A3 (final alpha2) back-to-back.
    //    Window A must end on A3 ("alpha_needle_two_339"), Window B must end on B2
    //    ("beta_needle_one_339"), and neither accepts stale or cross-window hits.
    handle
        .send(win_a.begin_global_search("shared filler rust".into(), 50))
        .unwrap();
    handle
        .send(win_b.begin_global_search("beta_needle_one_339".into(), 50))
        .unwrap();
    handle
        .send(win_a.begin_global_search("alpha_needle_two_339".into(), 50))
        .unwrap();

    let mut saw_a_final = false;
    let mut saw_b_final = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_a_final && saw_b_final) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for interleaved searches (saw_a_final={saw_a_final}, saw_b_final={saw_b_final})"
        );
        let ev = tokio::time::timeout(remaining, rx_primary.recv())
            .await
            .expect("timeout")
            .expect("channel open");
        if let CoreEvent::SearchResults {
            window_id,
            request_seq,
            ref query,
            ..
        } = ev
        {
            if window_id == win_a_id && request_seq == 3 && query == "alpha_needle_two_339" {
                saw_a_final = true;
            } else if window_id == win_b_id && request_seq == 2 && query == "beta_needle_one_339" {
                saw_b_final = true;
            }
        }
        win_a.apply_core_event(ev.clone());
        win_b.apply_core_event(ev);
    }

    assert_eq!(win_a.search_query, "alpha_needle_two_339");
    assert_eq!(win_a.search_hits.len(), 1);
    assert_eq!(win_a.search_hits[0].conversation_id, alpha2_cid);

    assert_eq!(win_b.search_query, "beta_needle_one_339");
    assert_eq!(win_b.search_hits.len(), 1);
    assert_eq!(win_b.search_hits[0].conversation_id, beta1_cid);

    handle.shutdown();
}

/// The user is told once per model when a server refuses one of their settings.
#[tokio::test]
async fn setting_that_the_server_refuses_is_reported_once() {
    let (base_url, _server) = spawn_temperature_refusing_server().await;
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

    let mut notices = Vec::new();
    for _ in 0..2 {
        let conversation = shale_core::ConversationId::new();
        handle
            .send(AppCommand::SendMessage {
                conversation_id: conversation,
                parent_id: None,
                content: "hi".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "o4-mini".into(),
                params: ModelParams {
                    temperature: Some(0.2),
                    ..ModelParams::default()
                },
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(10), |event| match event {
            CoreEvent::Notification { title, message, .. } if title == "Setting Not Used" => {
                notices.push(message);
                None
            }
            CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
            CoreEvent::StreamFinished {
                conversation_id, ..
            } if conversation_id == conversation => Some(()),
            _ => None,
        })
        .await;
    }
    assert_eq!(
        notices,
        ["o4-mini does not accept: Temperature. Its own default applies."]
    );
}

#[tokio::test]
async fn openai_refusal_stream_renders_and_persists_across_sqlite_reopen() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind refusal mock server");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");

    let chat_turn = Arc::new(AtomicUsize::new(0));
    let chat_turn_srv = Arc::clone(&chat_turn);
    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let chat_turn = Arc::clone(&chat_turn_srv);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let mut header_end = None;
                let mut content_length = 0usize;

                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }

                let turn = chat_turn.fetch_add(1, Ordering::SeqCst);
                let events: Vec<&str> = if turn == 0 {
                    // Turn 1: OpenAI refusal-only stream split across chunks + usage-only frame + [DONE].
                    vec![
                        r#"data: {"id":"chatcmpl-ref-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":""},"finish_reason":null}],"usage":null}"#,
                        r#"data: {"id":"chatcmpl-ref-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"refusal":"I can’t "},"finish_reason":null}],"usage":null}"#,
                        r#"data: {"id":"chatcmpl-ref-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"refusal":"help with "},"finish_reason":null}],"usage":null}"#,
                        r#"data: {"id":"chatcmpl-ref-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"refusal":"that."},"finish_reason":"stop"}],"usage":null}"#,
                        r#"data: {"id":"chatcmpl-ref-1","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":18,"completion_tokens":7,"total_tokens":25}}"#,
                        "data: [DONE]",
                    ]
                } else {
                    // Turn 2: normal content stream control case + usage-only frame + [DONE].
                    vec![
                        r#"data: {"id":"chatcmpl-ok-2","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"Here is a ","refusal":null},"finish_reason":null}],"usage":null}"#,
                        r#"data: {"id":"chatcmpl-ok-2","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"normal answer.","refusal":null},"finish_reason":"stop"}],"usage":null}"#,
                        r#"data: {"id":"chatcmpl-ok-2","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":29,"completion_tokens":5,"total_tokens":34}}"#,
                        "data: [DONE]",
                    ]
                };

                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if socket.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                for event in events {
                    let frame = format!("{event}\n\n");
                    let chunk = format!("{:x}\r\n{}\r\n", frame.len(), frame);
                    if socket.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                }
                let _ = socket.write_all(b"0\r\n\r\n").await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("shale_refusal_e2e.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAi).await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: ProviderKind::OpenAi.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-openai-refusal"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAi) => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Refusal Stream E2E".into()),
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

    // Turn 1: Refusal-only stream.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Disallowed request".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let mut streamed_refusal = String::new();
    let (refusal_msg_id, refusal_usage) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamDelta {
                conversation_id,
                text_delta,
                ..
            } if conversation_id == conv_id => {
                streamed_refusal.push_str(&text_delta);
                None
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                usage,
                status,
                ..
            } if conversation_id == conv_id => {
                assert_eq!(status, MessageStatus::Complete);
                Some((message_id, usage))
            }
            CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
            _ => None,
        })
        .await;

    assert_eq!(streamed_refusal, "I can’t help with that.");
    let refusal_usage = refusal_usage.expect("usage-only frame should populate usage");
    assert_eq!(refusal_usage.input_tokens, 18);
    assert_eq!(refusal_usage.output_tokens, 7);

    // Turn 2: Normal content stream control case on the same conversation.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(refusal_msg_id),
            content: "Allowed follow-up".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let mut streamed_normal = String::new();
    let (normal_msg_id, normal_usage) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                ..
            } if conversation_id == conv_id && message_id != refusal_msg_id => {
                streamed_normal.push_str(&text_delta);
                None
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                usage,
                status,
                ..
            } if conversation_id == conv_id && message_id != refusal_msg_id => {
                assert_eq!(status, MessageStatus::Complete);
                Some((message_id, usage))
            }
            CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
            _ => None,
        })
        .await;

    assert_eq!(streamed_normal, "Here is a normal answer.");
    let normal_usage = normal_usage.expect("normal turn usage");
    assert_eq!(normal_usage.input_tokens, 29);
    assert_eq!(normal_usage.output_tokens, 5);

    // Shut down engine and reopen the SQLite file from disk to verify persistence.
    handle.shutdown();
    drop(store);

    let reopened_store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let persisted_tree = reopened_store.load_tree(conv_id).unwrap();
    let persisted_refusal = persisted_tree
        .get(refusal_msg_id)
        .expect("refusal message persisted");
    assert_eq!(persisted_refusal.content, "I can’t help with that.");
    assert_eq!(persisted_refusal.status, MessageStatus::Complete);
    assert_eq!(persisted_refusal.usage, Some(refusal_usage));

    let persisted_normal = persisted_tree
        .get(normal_msg_id)
        .expect("normal message persisted");
    assert_eq!(persisted_normal.content, "Here is a normal answer.");
    assert_eq!(persisted_normal.status, MessageStatus::Complete);
    assert_eq!(persisted_normal.usage, Some(normal_usage));

    // Also verify reloading through a restarted ShaleEngine emits the persisted refusal text.
    let (handle2, mut rx2) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        reopened_store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx2).await;
    handle2
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .unwrap();
    let reloaded_tree = recv_until(&mut rx2, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(
        reloaded_tree.get(refusal_msg_id).unwrap().content,
        "I can’t help with that."
    );
    assert_eq!(
        reloaded_tree.get(normal_msg_id).unwrap().content,
        "Here is a normal answer."
    );

    handle2.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn global_search_filters_flow_through_engine_to_sql() {
    use shale_core::{Conversation, Message, Role};
    use shale_ui::ShaleUiState;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    for i in 0..60 {
        let conv = Conversation::new(format!("Assistant Noise {i}"));
        store.create_conversation(&conv).unwrap();
        let msg = Message::assistant(
            conv.id,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            format!("tokio tokio tokio tokio worker note {i}"),
            MessageStatus::Complete,
        );
        store.insert_message(&msg).unwrap();
    }

    let user_conv = Conversation::new("User Distant Code");
    store.create_conversation(&user_conv).unwrap();
    let filler = "prose ".repeat(45);
    let user_msg = Message::user(
        user_conv.id,
        None,
        format!("tokio question {filler}\n```rust\nasync fn run() {{}}\n```"),
    );
    let user_msg_id = user_msg.id;
    store.insert_message(&user_msg).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut ui = ShaleUiState::default();
    ui.global_search_role_filter = Some(Role::User);
    ui.global_search_has_code_only = true;
    let cmd = ui.begin_global_search("tokio".into(), 50);
    handle.send(cmd).unwrap();

    let hits = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        ui.apply_core_event(ev.clone());
        match ev {
            CoreEvent::SearchResults {
                request_seq, hits, ..
            } if request_seq == ui.search_request_seq => Some(hits),
            _ => None,
        }
    })
    .await;

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, Some(user_msg_id));
    assert_eq!(hits[0].role, Role::User);
    assert!(hits[0].has_code);
    assert!(
        !hits[0].snippet.contains('`'),
        "snippet should exclude the distant code fence: {:?}",
        hits[0].snippet
    );
    assert_eq!(ui.filtered_search_hits(), hits);

    handle.shutdown_and_wait().await;
}
