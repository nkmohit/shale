//! End-to-end integration tests for [`ShaleEngine`] wired against
//! `shale-store`, `shale-providers`, `shale-mcp`, and `shale-bench`'s local
//! OpenAI-compatible mock SSE server (`127.0.0.1:0`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine, seed_demo_data};
use shale_bench::{
    DEFAULT_SEED, MOCK_ARENA_MODELS, MockServerConfig, SeedConfig, expected_response_tokens,
    export_chatgpt_json, spawn_mock_server,
};
use shale_core::{
    AppCommand, ArenaTarget, CoreEvent, CostPeriod, ExportFormat, MessageStatus, ModelParams,
    NotificationLevel, ProviderConfig, ProviderKind, SecretKey, ToolApprovalState,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;

async fn recv_until<F, T>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

async fn configure_openai_compat_provider(
    handle: &shale_app::EngineHandle,
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    base_url: String,
    kind: ProviderKind,
) {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.kind == kind) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

async fn wait_bootstrap(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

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
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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
            query: "Q4_K_M Qwen".into(),
            limit: 10,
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
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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

/// Spawns a tiny local OpenAI-compatible SSE server that returns `calls_per_turn`
/// MCP tool calls on Round 1 (picking tool wire names from the incoming `tools`
/// schema) and streams a normal text reply on Round 2 once a `role: "tool"`
/// message appears in `messages`.
async fn spawn_tool_call_mock_server(
    calls_per_turn: usize,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tool-call mock server");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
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

                let body_bytes = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);

                let has_tool_result = req_json
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|msg| msg.get("role").and_then(|r| r.as_str()) == Some("tool"))
                    });

                let mut sse = String::new();
                if has_tool_result {
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round2",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "content": "Tool round finished cleanly." },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round2",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 6 }
                    });
                    sse.push_str(&format!("data: {chunk1}\n\n"));
                    sse.push_str(&format!("data: {chunk2}\n\n"));
                    sse.push_str("data: [DONE]\n\n");
                } else {
                    let wire_names: Vec<String> = req_json
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|item| {
                                    item.get("function")
                                        .and_then(|f| f.get("name"))
                                        .and_then(|n| n.as_str())
                                        .map(str::to_owned)
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let mut tool_calls_json = Vec::new();
                    for idx in 0..calls_per_turn {
                        let name = wire_names
                            .get(idx % wire_names.len().max(1))
                            .cloned()
                            .unwrap_or_else(|| "echo_tool".to_owned());
                        tool_calls_json.push(serde_json::json!({
                            "index": idx,
                            "id": format!("call_mock_{idx}"),
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": serde_json::json!({"msg": format!("call-{idx}")}).to_string()
                            }
                        }));
                    }
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "tool_calls": tool_calls_json },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "tool_calls"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 4 }
                    });
                    sse.push_str(&format!("data: {chunk1}\n\n"));
                    sse.push_str(&format!("data: {chunk2}\n\n"));
                    sse.push_str("data: [DONE]\n\n");
                }

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, task)
}

/// Builds a minimal Python 3 stdio MCP server config advertising `echo_tool` and
/// `second_tool`. If `crash_flag` is created on disk, the server immediately
/// aborts with `os._exit(1)` to simulate an abrupt subprocess crash.
fn mock_stdio_mcp_config(
    server_id: &str,
    crash_flag: &std::path::Path,
) -> shale_core::McpServerConfig {
    let script = r#"
import json, os, sys, threading, time

crash_flag = sys.argv[1]
def watch_crash():
    while True:
        if os.path.exists(crash_flag):
            os._exit(1)
        time.sleep(0.02)

threading.Thread(target=watch_crash, daemon=True).start()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [
                    {
                        "name": "echo_tool",
                        "description": "Echoes a message",
                        "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                    },
                    {
                        "name": "second_tool",
                        "description": "Second mock tool",
                        "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                    }
                ]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": "echo:" + str(args.get("msg", ""))}],
                "isError": False
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif msg_id is not None:
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": {}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;
    shale_core::McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                crash_flag.display().to_string(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Stdio server whose `echo_tool` blocks until `notifications/cancelled` and
/// records that notification. `started_flag` is created once `tools/call` is
/// on the wire so a test can Stop only after execution has begun.
fn mock_stdio_slow_mcp_config(
    server_id: &str,
    started_flag: &std::path::Path,
    cancel_log: &std::path::Path,
) -> shale_core::McpServerConfig {
    let script = r#"
import json, sys, threading, time

started_flag = sys.argv[1]
cancel_log = sys.argv[2]
out_lock = threading.Lock()
cancel_lock = threading.Lock()
cancelled_ids = set()

def send(obj):
    line = json.dumps(obj) + "\n"
    with out_lock:
        sys.stdout.write(line)
        sys.stdout.flush()

def run_call(msg_id):
    with open(started_flag, "w", encoding="utf-8") as fh:
        fh.write("started\n")
        fh.flush()
    key = str(msg_id)
    deadline = time.time() + 15
    while time.time() < deadline:
        with cancel_lock:
            if key in cancelled_ids:
                return
        time.sleep(0.02)
    send({
        "jsonrpc": "2.0",
        "id": msg_id,
        "result": {
            "content": [{"type": "text", "text": "should-not-finish"}],
            "isError": False,
        },
    })

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = msg.get("method")
    msg_id = msg.get("id", None)
    if method == "initialize" and msg_id is not None:
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-slow-mcp", "version": "0.1.0"},
            },
        })
    elif method == "tools/list" and msg_id is not None:
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "echo_tool",
                    "description": "Blocks until cancelled",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"msg": {"type": "string"}},
                    },
                }]
            },
        })
    elif method == "tools/call" and msg_id is not None:
        threading.Thread(target=run_call, args=(msg_id,), daemon=True).start()
    elif method == "notifications/cancelled":
        params = msg.get("params") or {}
        reason = str(params.get("reason") or "")
        request_id = params.get("requestId")
        with open(cancel_log, "a", encoding="utf-8") as fh:
            fh.write("notifications/cancelled " + reason + "\n")
            fh.flush()
        if request_id is not None:
            with cancel_lock:
                cancelled_ids.add(str(request_id))
    elif msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
"#;
    shale_core::McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                started_flag.display().to_string(),
                cancel_log.display().to_string(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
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

#[tokio::test]
async fn stop_generation_on_conversation_a_leaves_conversation_b_pending_mcp_approval_untouched() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("no_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    // Connect our mock stdio MCP server.
    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-fs", &crash_flag),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_a = shale_core::ConversationId::new();
    let conv_b = shale_core::ConversationId::new();

    for (cid, prompt) in [(conv_a, "Run tool for A"), (conv_b, "Run tool for B")] {
        handle
            .send(AppCommand::SendMessage {
                conversation_id: cid,
                parent_id: None,
                content: prompt.into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4.1".into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
    }

    // Wait until BOTH conversations have pending MCP tool approval requests.
    let mut approval_a = None;
    let mut approval_b = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while approval_a.is_none() || approval_b.is_none() {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                } => {
                    if conversation_id == conv_a {
                        approval_a = Some((message_id, tool_call.id));
                    } else if conversation_id == conv_b {
                        approval_b = Some((message_id, tool_call.id));
                    }
                }
                CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for both ToolApprovalRequested events");

    let (msg_a, _tc_a) = approval_a.unwrap();
    let (msg_b, tc_b) = approval_b.unwrap();

    // Stop generation in Conversation A ONLY.
    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_a,
            message_id: Some(msg_a),
        })
        .unwrap();

    // Conversation A must finish as Cancelled, while Conversation B must NOT be cancelled or denied.
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status,
            ..
        } if conversation_id == conv_a => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        CoreEvent::StreamFinished {
            conversation_id, ..
        } if conversation_id == conv_b => {
            panic!("Conversation B must not be stopped when Conversation A stops");
        }
        CoreEvent::ToolCallUpdated {
            conversation_id,
            tool_call,
            ..
        } if conversation_id == conv_b
            && matches!(
                tool_call.approval,
                shale_core::ToolApprovalState::Denied { .. }
            ) =>
        {
            panic!("Conversation B's pending MCP approval was wrongly denied!");
        }
        _ => None,
    })
    .await;

    assert_eq!(
        store.get_message(msg_a).unwrap().status,
        MessageStatus::Cancelled
    );

    // Approve Conversation B's still-pending tool call and verify it executes and finishes cleanly.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_b,
            message_id: msg_b,
            tool_call_id: tc_b,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_b && message_id == msg_b => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error on B: {error}"),
        _ => None,
    })
    .await;

    let persisted_b = store.get_message(msg_b).unwrap();
    assert_eq!(persisted_b.status, MessageStatus::Complete);
    assert!(persisted_b.content.contains("Tool round finished cleanly."));

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn cancelling_during_multi_tool_loop_halts_immediately_without_further_approvals() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(2).await;
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("no_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-multi", &crash_flag),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-multi"
                    && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools.len() >= 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Invoke two tools in one turn.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    // Wait for the FIRST tool approval request, then immediately stop generation.
    let first_msg_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(first_msg_id),
        })
        .unwrap();

    let mut extra_approval_requests = 0usize;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id, ..
        } if conversation_id == conv_id => {
            extra_approval_requests += 1;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == first_msg_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        _ => None,
    })
    .await;

    assert_eq!(
        extra_approval_requests, 0,
        "cancelled multi-tool loop must never request approval for subsequent tool calls"
    );
    assert_eq!(
        store.get_message(first_msg_id).unwrap().status,
        MessageStatus::Cancelled
    );

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn stop_during_executing_tool_call_records_cancelled_after_start_not_denied() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let started_flag = tmp.path().join("tool-started");
    let cancel_log = tmp.path().join("cancel-log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_slow_mcp_config("mock-slow", &started_flag, &cancel_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-slow" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Run the slow tool.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let (msg_id, tool_call_id) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } if conversation_id == conv_id => Some((message_id, tool_call.id)),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id,
        })
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if started_flag.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("tools/call was not dispatched");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == msg_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let persisted = store.get_message(msg_id).unwrap();
    assert_eq!(persisted.status, MessageStatus::Cancelled);
    let tool_call = persisted
        .tool_calls
        .iter()
        .find(|tc| tc.id == tool_call_id)
        .expect("persisted tool call");
    assert!(
        !matches!(tool_call.approval, ToolApprovalState::Denied { .. }),
        "SQLite stored an in-flight stop as Denied: {:?}",
        tool_call.approval
    );
    assert_eq!(
        tool_call.approval,
        ToolApprovalState::Cancelled {
            reason: "user cancelled".into()
        }
    );
    let output = tool_call.output.as_ref().expect("tool output");
    assert!(output.is_error);
    assert_eq!(
        output.content,
        "cancelled after start; may have side effects"
    );

    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&cancel_log)
                && text.contains("notifications/cancelled user cancelled")
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server never observed notifications/cancelled");
    assert!(
        !observed.contains("notifications/cancelled timeout"),
        "stop sent a timeout cancellation: {observed}"
    );

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn stop_during_persist_of_auto_approved_tool_does_not_dispatch() {
    struct ClearPause(shale_core::ConversationId);
    impl Drop for ClearPause {
        fn drop(&mut self) {
            shale_app::engine::clear_pause_after_tool_persist(self.0);
        }
    }

    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let started_flag = tmp.path().join("tool-started");
    let cancel_log = tmp.path().join("cancel-log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_slow_mcp_config("mock-slow", &started_flag, &cancel_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-slow" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools.iter().any(|tool| tool.name == "echo_tool") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: "mock-slow".into(),
            tool_name: "echo_tool".into(),
            allowed: true,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences
                .always_allow_tools
                .iter()
                .any(|key| key == "mock-slow::echo_tool") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    let _pause = ClearPause(conv_id);
    shale_app::engine::pause_after_tool_persist(conv_id);

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Run the slow tool.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let (msg_id, tool_call_id) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(tree) = store.load_tree(conv_id)
                && let Some(msg) = tree.all_messages().find(|msg| !msg.tool_calls.is_empty())
            {
                let tool_call = &msg.tool_calls[0];
                assert_eq!(
                    tool_call.approval,
                    ToolApprovalState::Approved,
                    "always-allow must approve before dispatch"
                );
                return (msg.id, tool_call.id);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("auto-approved tool call was not persisted");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == msg_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("always-allow call must not ask for approval");
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let persisted = store.get_message(msg_id).unwrap();
    let tool_call = persisted
        .tool_calls
        .iter()
        .find(|tc| tc.id == tool_call_id)
        .expect("persisted tool call");
    assert_eq!(
        tool_call.approval,
        ToolApprovalState::Denied {
            reason: "generation stopped".into()
        }
    );
    let output = tool_call.output.as_ref().expect("tool output");
    assert_eq!(output.content, "Generation stopped by user.");
    assert!(
        !started_flag.exists(),
        "Stop during persist must not dispatch tools/call"
    );
    let cancel_text = std::fs::read_to_string(&cancel_log).unwrap_or_default();
    assert!(
        !cancel_text.contains("notifications/cancelled"),
        "unstarted stop contacted the server: {cancel_text}"
    );

    handle.shutdown();
    mock_task.abort();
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
async fn mcp_subprocess_crash_emits_mcp_servers_updated_with_error_status() {
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("trigger_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("crash-test-mcp", &crash_flag),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "crash-test-mcp"
                    && matches!(st, shale_core::McpServerStatus::Connected { tool_count: 2 })
            }) && tools.len() == 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Trigger an abrupt subprocess exit (`os._exit(1)`) without any engine command.
    std::fs::write(&crash_flag, "boom").unwrap();

    // The engine's background `subscribe_changes()` listener must emit McpServersUpdated
    // with Error/Disconnected status and zero exposed tools.
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "crash-test-mcp"
                    && matches!(
                        st,
                        shale_core::McpServerStatus::Error(_)
                            | shale_core::McpServerStatus::Disconnected
                    )
            }) && tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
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
            prompt: "What does Pin guarantee in Rust?".into(),
            response: String::new(),
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            usage: None,
            latency: None,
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
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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
        CoreEvent::ArenaStarted { session } => Some(session.id),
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

/// Issue #127: a tool call that reaches the output limit must not be executed,
/// even when the argument prefix is valid JSON. The turn ends as a stream error
/// and the provider is not asked for another round.
#[tokio::test]
async fn length_truncated_tool_call_is_not_executed() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncated tool mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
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
                requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let arguments = serde_json::json!({"path": "notes.txt"}).to_string();
                let chunk1 = serde_json::json!({
                    "id": "chatcmpl-trunc",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_trunc",
                                "type": "function",
                                "function": { "name": wire_name, "arguments": arguments }
                            }]
                        },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let chunk2 = serde_json::json!({
                    "id": "chatcmpl-trunc",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 40 }
                });
                let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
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

    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt with a long body.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("truncated tool call must not be sent for approval or execution")
        }
        CoreEvent::StreamFinished { .. } => {
            panic!("truncated tool turn must not finish as a successful generation")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
        } if conversation_id == conv_id => {
            assert!(
                error.contains("token limit"),
                "user must learn the output was cut off, got {error}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "the tool loop must not continue after an output-limit cutoff"
    );
    assert!(
        !call_log.exists(),
        "MCP tools/call must not run for a truncated tool call"
    );

    recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::CostSummaryUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    let persisted = store.get_message(message_id).unwrap();
    match &persisted.status {
        MessageStatus::Error(err) => {
            assert!(
                err.contains("token limit"),
                "persisted error should explain the cutoff, got {err}"
            );
        }
        other => panic!("expected persisted error status, got {other:?}"),
    }
    assert_eq!(
        persisted.usage.map(|usage| usage.output_tokens),
        Some(40),
        "truncated tool turns must keep the provider usage"
    );
    assert_eq!(persisted.tool_calls.len(), 1);
    let call = &persisted.tool_calls[0];
    assert_eq!(call.tool_name, "write_file");
    assert_eq!(call.arguments, serde_json::json!({"path": "notes.txt"}));
    let output = call.output.as_ref().expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("token limit"));
    assert!(matches!(
        call.approval,
        shale_core::ToolApprovalState::Denied { .. }
    ));

    handle.shutdown();
    mock_task.abort();
}

/// A content-filter stop must not execute a tool call, even when its arguments
/// are a complete JSON object.
#[tokio::test]
async fn content_filter_tool_call_is_not_executed() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind content-filter mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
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
                requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let arguments = serde_json::json!({"path": "notes.txt"}).to_string();
                let chunk1 = serde_json::json!({
                    "id": "chatcmpl-filter",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_filter",
                                "type": "function",
                                "function": { "name": wire_name, "arguments": arguments }
                            }]
                        },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let chunk2 = serde_json::json!({
                    "id": "chatcmpl-filter",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "content_filter" }],
                    "usage": { "prompt_tokens": 4, "completion_tokens": 9 }
                });
                let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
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
    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("content-filtered tool call must not be sent for approval")
        }
        CoreEvent::StreamFinished { .. } => {
            panic!("content-filtered tool turn must not finish as a successful generation")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
        } if conversation_id == conv_id => {
            assert!(
                error.contains("content filter"),
                "user must learn the turn was filtered, got {error}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(!call_log.exists(), "MCP tools/call must not run");

    let persisted = store.get_message(message_id).unwrap();
    match &persisted.status {
        MessageStatus::Error(err) => assert!(err.contains("content filter"), "{err}"),
        other => panic!("expected persisted error status, got {other:?}"),
    }
    assert_eq!(persisted.tool_calls.len(), 1);
    assert_eq!(
        persisted.tool_calls[0].arguments,
        serde_json::json!({"path": "notes.txt"})
    );
    let output = persisted.tool_calls[0]
        .output
        .as_ref()
        .expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("content filter"));

    handle.shutdown();
    mock_task.abort();
}

/// A normal `tool_calls` finish with non-object arguments must not execute the
/// tool. The error result is sent back so the model can repair the call.
#[tokio::test]
async fn invalid_tool_arguments_are_refused_and_the_loop_continues() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind invalid-args mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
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
                let n = requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let sse = if n == 0 {
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-bad",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_bad",
                                    "type": "function",
                                    "function": { "name": wire_name, "arguments": "{\"path\":" }
                                }]
                            },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-bad",
                        "object": "chat.completion.chunk",
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
                    });
                    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                } else {
                    let chunk = serde_json::json!({
                        "id": "chatcmpl-repair",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "content": "I could not complete that tool call." },
                            "finish_reason": "stop"
                        }]
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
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
    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("incomplete tool arguments must not be sent for approval")
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => {
            panic!("repair round should finish, got stream error: {error}")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert!(!call_log.exists(), "MCP tools/call must not run");
    let persisted = store.get_message(message_id).unwrap();
    assert!(persisted.content.contains("could not complete"));
    assert_eq!(persisted.tool_calls.len(), 1);
    let output = persisted.tool_calls[0]
        .output
        .as_ref()
        .expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("not a JSON object"));

    handle.shutdown();
    mock_task.abort();
}

fn logging_stdio_mcp_config(
    server_id: &str,
    call_log: &std::path::Path,
) -> shale_core::McpServerConfig {
    let script = r#"
import json, sys
log_path = sys.argv[1]
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
            }
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "write_file",
                    "description": "Write a file",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"}
                        }
                    }
                }]
            }
        }
    elif method == "tools/call":
        with open(log_path, "w", encoding="utf-8") as fh:
            json.dump(msg.get("params", {}), fh)
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"content": [{"type": "text", "text": "wrote"}], "isError": False}
        }
    elif msg_id is not None:
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    shale_core::McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                call_log.display().to_string(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

#[tokio::test]
async fn fork_and_reimport_do_not_inflate_engine_cost_summary() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("in-memory store"));

    let conv = shale_core::Conversation::new("E2E Cost Dedup");
    let conv_id = conv.id;
    let mut tree = shale_core::ConversationTree::new(conv);
    let u1 = tree
        .insert_message(shale_core::Message::user(
            conv_id,
            None,
            "Benchmark token accounting",
        ))
        .expect("insert user message");
    let mut a1 = shale_core::Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Token accounting verified.",
        MessageStatus::Complete,
    );
    a1.usage = Some(shale_core::TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    a1.latency = Some(shale_core::ResponseLatency::from_metrics(110, 1_400, 100));
    let a1_id = tree.insert_message(a1).expect("insert assistant message");
    store.save_tree(&tree).expect("save original tree");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Baseline cost summary via engine.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let baseline = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(baseline.total_requests, 1);
    assert_eq!(baseline.total_usage.input_tokens, 1_000_000);
    assert!((baseline.total_cost_usd - 2.5).abs() < 1e-9);

    // Fork conversation via engine command.
    handle
        .send(AppCommand::ForkConversation {
            conversation_id: conv_id,
            pivot_message_id: a1_id,
            new_title: Some("E2E Cost Dedup (Fork)".into()),
        })
        .unwrap();
    let forked_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id != conv_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(forked_tree.len(), 2);
    for msg in forked_tree.all_messages() {
        assert_eq!(msg.usage, None);
        assert_eq!(msg.latency, None);
    }

    // Re-import the exported original conversation with skip_existing=false.
    let exported = shale_store::export_conversation_json(&tree).expect("export json");
    let dup_report = store
        .import_auto(
            exported.as_bytes(),
            shale_store::ImportOptions {
                skip_existing: false,
                ..shale_store::ImportOptions::default()
            },
        )
        .expect("re-import json");
    assert_eq!(dup_report.conversations_imported, 1);

    // Cost summary requested through the engine must remain identical (no double-counting).
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let after = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(after.total_requests, 1);
    assert_eq!(after.total_usage.input_tokens, 1_000_000);
    assert!((after.total_cost_usd - 2.5).abs() < 1e-9);

    drop(handle);
}

/// Issue #109: tool calls requested on the final allowed tool round must not be
/// silently dropped or marked `MessageStatus::Complete`. Each unexecuted call is
/// persisted and emitted as `Denied`, the turn finishes with `MessageStatus::Error`
/// (`CoreEvent::StreamError`), and a `Warning` notification is emitted.
#[tokio::test]
async fn last_round_tool_calls_are_recorded_denied_and_not_marked_complete() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind max-tool-rounds mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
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

                let req_num = requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());

                let sse = if req_num == 0 {
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round-0",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "content": "Writing step 1...",
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_round_0",
                                    "type": "function",
                                    "function": {
                                        "name": wire_name,
                                        "arguments": serde_json::json!({"path": "step1.txt", "content": "one"}).to_string()
                                    }
                                }]
                            },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round-0",
                        "object": "chat.completion.chunk",
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
                    });
                    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                } else {
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round-1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "content": "Now let me write step 2...",
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_round_1_a",
                                        "type": "function",
                                        "function": {
                                            "name": wire_name,
                                            "arguments": serde_json::json!({"path": "step2a.txt", "content": "two-a"}).to_string()
                                        }
                                    },
                                    {
                                        "index": 1,
                                        "id": "call_round_1_b",
                                        "type": "function",
                                        "function": {
                                            "name": wire_name,
                                            "arguments": serde_json::json!({"path": "step2b.txt", "content": "two-b"}).to_string()
                                        }
                                    }
                                ]
                            },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round-1",
                        "object": "chat.completion.chunk",
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 7 }
                    });
                    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut cfg = test_engine_config();
    cfg.max_tool_rounds = 2;
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        cfg,
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && !tools.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write multiple files in a loop.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    // Round 0 requests approval for call_round_0; approve it so the loop advances to round 1.
    let (round0_msg_id, round0_call_id) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            } if conversation_id == conv_id => {
                assert_eq!(tool_call.provider_call_id.as_deref(), Some("call_round_0"));
                Some((message_id, tool_call.id))
            }
            CoreEvent::StreamFinished { .. } => {
                panic!("turn must not finish before round 0 tool call runs")
            }
            _ => None,
        })
        .await;

    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: round0_msg_id,
            tool_call_id: round0_call_id,
        })
        .unwrap();

    // Round 1 hits max_tool_rounds (2) with 2 pending calls: must emit StreamError + Warning
    // notification, never ToolApprovalRequested for round 1 and never StreamFinished.
    let mut emitted_denied_ids = Vec::new();
    let mut stream_error_msg_id = None;
    let mut warning_seen = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while stream_error_msg_id.is_none() || !warning_seen {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for StreamError and Warning notification");
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out receiving event")
            .expect("event channel closed");
        match ev {
            CoreEvent::ToolApprovalRequested { tool_call, .. } => {
                panic!(
                    "last-round tool call {:?} must not be sent for approval",
                    tool_call.provider_call_id
                );
            }
            CoreEvent::StreamFinished { .. } => {
                panic!("turn capped by max_tool_rounds must not emit StreamFinished/Complete");
            }
            CoreEvent::ToolCallUpdated {
                conversation_id,
                tool_call,
                ..
            } if conversation_id == conv_id => {
                if matches!(
                    &tool_call.approval,
                    shale_core::ToolApprovalState::Denied { reason }
                        if reason == "max tool rounds (2) reached"
                ) && let Some(pid) = tool_call.provider_call_id
                {
                    emitted_denied_ids.push(pid);
                }
            }
            CoreEvent::StreamError {
                conversation_id,
                message_id,
                error,
            } if conversation_id == conv_id => {
                assert!(
                    error.contains("max tool rounds (2) reached"),
                    "StreamError should mention max tool rounds, got: {error}"
                );
                assert!(
                    error.contains("2 tool calls were not executed"),
                    "StreamError should report skipped call count, got: {error}"
                );
                stream_error_msg_id = Some(message_id);
            }
            CoreEvent::Notification {
                level: NotificationLevel::Warning,
                title,
                message,
            } if title == "Tool Round Limit Reached" => {
                assert!(
                    message.contains("max tool rounds (2) reached"),
                    "Warning notification should mention max tool rounds, got: {message}"
                );
                warning_seen = true;
            }
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                title,
                message,
            } => panic!("unexpected error notification: {title}: {message}"),
            _ => {}
        }
    }

    let message_id = stream_error_msg_id.expect("StreamError message_id");
    assert_eq!(
        emitted_denied_ids,
        vec!["call_round_1_a".to_owned(), "call_round_1_b".to_owned()],
        "both last-round tool calls must be emitted as Denied"
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "engine must stop after round 1 (max_tool_rounds = 2)"
    );
    let logged = std::fs::read_to_string(&call_log).expect("round 0 tool call logged");
    assert!(
        logged.contains("step1.txt")
            && !logged.contains("step2a.txt")
            && !logged.contains("step2b.txt"),
        "only round 0 tool call should have executed, got: {logged}"
    );

    let persisted = store.get_message(message_id).unwrap();
    match &persisted.status {
        MessageStatus::Error(err) => {
            assert!(
                err.contains("max tool rounds (2) reached"),
                "persisted status should explain max tool rounds, got: {err}"
            );
        }
        other => panic!("expected persisted MessageStatus::Error, got {other:?}"),
    }
    let usage = persisted.usage.expect("combined usage preserved");
    assert_eq!(usage.input_tokens, 30);
    assert_eq!(usage.output_tokens, 12);
    assert!(persisted.latency.is_some());

    assert_eq!(persisted.tool_calls.len(), 3);
    assert_eq!(
        persisted.tool_calls[0].provider_call_id.as_deref(),
        Some("call_round_0")
    );
    assert_eq!(
        persisted.tool_calls[0].approval,
        shale_core::ToolApprovalState::Approved
    );
    assert!(
        persisted.tool_calls[0]
            .output
            .as_ref()
            .is_some_and(|o| !o.is_error)
    );

    for (idx, (expected_pid, expected_path)) in [
        ("call_round_1_a", "step2a.txt"),
        ("call_round_1_b", "step2b.txt"),
    ]
    .into_iter()
    .enumerate()
    {
        let tc = &persisted.tool_calls[idx + 1];
        assert_eq!(tc.provider_call_id.as_deref(), Some(expected_pid));
        assert_eq!(tc.tool_name, "write_file");
        assert_eq!(tc.round_index, Some(1));
        assert_eq!(
            tc.arguments.get("path").and_then(|v| v.as_str()),
            Some(expected_path)
        );
        assert_eq!(
            tc.approval,
            shale_core::ToolApprovalState::Denied {
                reason: "max tool rounds (2) reached".to_owned(),
            }
        );
        let out = tc.output.as_ref().expect("denied output");
        assert!(out.is_error);
        assert_eq!(out.content, "max tool rounds (2) reached");
    }

    handle.shutdown();
    mock_task.abort();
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

    // 1. RunQuickAsk streams deltas in place without creating any persisted conversation.
    handle
        .send(AppCommand::RunQuickAsk {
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

/// Issue #110: Arena runs must be included in `Store::compute_cost_summary` /
/// monthly spend analytics, emit updated `CoreEvent::CostSummaryUpdated` when
/// columns finish, and must not double-count when a winner is continued in chat.
#[tokio::test]
async fn arena_run_updates_cost_summary_and_continue_winner_does_not_double_count() {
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
    configure_openai_compat_provider(&handle, &mut rx, mock.base_url_v1(), ProviderKind::OpenAi)
        .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: ProviderKind::OpenAi.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-arena-cost-110"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAi) => Some(()),
        _ => None,
    })
    .await;

    // 1. Baseline cost summary is empty.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let baseline = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(baseline.total_requests, 0);
    assert!((baseline.total_cost_usd - 0.0).abs() < 1e-12);

    // 2. Run a 2-model Arena on priced OpenAI models.
    let prompt = "Explain borrow checker lifetimes concisely.".to_owned();
    let targets = vec![
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            params: ModelParams::default(),
        },
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        },
    ];
    handle
        .send(AppCommand::RunArena {
            prompt: prompt.clone(),
            targets,
        })
        .unwrap();

    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session } => Some(session.id),
        _ => None,
    })
    .await;

    let mut finished_cols: HashMap<usize, (Option<shale_core::TokenUsage>, Option<f64>)> =
        HashMap::new();
    let mut col0_text = String::new();
    let mut latest_cost_summary = None;

    tokio::time::timeout(Duration::from_secs(10), async {
        while finished_cols.len() < 2
            || latest_cost_summary
                .as_ref()
                .is_none_or(|s: &shale_core::CostSummary| s.total_requests < 2)
        {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaDelta {
                    session_id: sid,
                    column_index: 0,
                    text_delta,
                    ..
                } if sid == session_id => {
                    col0_text.push_str(&text_delta);
                }
                CoreEvent::ArenaColumnFinished {
                    session_id: sid,
                    column_index,
                    usage,
                    cost_usd,
                    status,
                    ..
                } if sid == session_id => {
                    assert_eq!(status, MessageStatus::Complete);
                    finished_cols.insert(column_index, (usage, cost_usd));
                }
                CoreEvent::CostSummaryUpdated { summary, .. } => {
                    latest_cost_summary = Some(summary);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for arena columns and automatic CostSummaryUpdated");

    let after_arena = latest_cost_summary.expect("automatic CostSummaryUpdated emitted");
    assert_eq!(after_arena.total_requests, 2);
    assert_eq!(after_arena.unpriced_requests, 0);
    assert!(
        after_arena.total_cost_usd > 0.0,
        "expected positive arena USD spend, got {}",
        after_arena.total_cost_usd
    );

    let expected_cost: f64 = finished_cols
        .values()
        .map(|(_, cost)| cost.expect("priced OpenAI column should have cost_usd"))
        .sum();
    let expected_input_tokens: u64 = finished_cols
        .values()
        .map(|(usage, _)| usage.expect("column usage").input_tokens)
        .sum();
    let expected_output_tokens: u64 = finished_cols
        .values()
        .map(|(usage, _)| usage.expect("column usage").output_tokens)
        .sum();
    assert!(
        (after_arena.total_cost_usd - expected_cost).abs() < 1e-12,
        "summary cost {} != sum of column costs {}",
        after_arena.total_cost_usd,
        expected_cost
    );
    assert_eq!(after_arena.total_usage.input_tokens, expected_input_tokens);
    assert_eq!(
        after_arena.total_usage.output_tokens,
        expected_output_tokens
    );
    assert!(
        after_arena
            .by_model
            .iter()
            .any(|r| r.provider_kind == ProviderKind::OpenAi && r.model_id == "gpt-4o")
    );
    assert!(
        after_arena
            .by_model
            .iter()
            .any(|r| r.provider_kind == ProviderKind::OpenAi && r.model_id == "gpt-4.1")
    );

    // 3. Pick winner and continue winner in chat (same command emitted by Arena UI).
    handle
        .send(AppCommand::PickArenaWinner {
            session_id,
            column_index: 0,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaWinnerPicked {
            session_id: sid,
            column_index: 0,
        } if sid == session_id => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::PromoteQuickAsk {
            prompt,
            response: col0_text,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            usage: None,
            latency: None,
        })
        .unwrap();
    let promoted_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(promoted_tree.len(), 2);

    // 4. Request cost summary again: continuing winner must NOT double-count.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let after_continue = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(after_continue.total_requests, 2);
    assert!((after_continue.total_cost_usd - after_arena.total_cost_usd).abs() < 1e-12);
    assert_eq!(after_continue.total_usage, after_arena.total_usage);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn engine_cost_summary_filters_real_periods_and_preserves_monthly_summary() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let now = chrono::Utc::now();

    let conv = shale_core::Conversation::new("Engine Cost Periods");
    store.create_conversation(&conv).unwrap();

    for (days_ago, input_tokens) in [(2_i64, 1_000_000_u64), (15, 2_000_000), (60, 4_000_000)] {
        let mut msg = shale_core::Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-5.4",
            format!("msg {days_ago}d ago"),
            MessageStatus::Complete,
        );
        msg.created_at = now - chrono::Duration::days(days_ago);
        msg.usage = Some(shale_core::TokenUsage {
            input_tokens,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        });
        store.insert_message(&msg).unwrap();
    }

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let unit_cost_1m = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        &shale_core::TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        },
    )
    .expect("gpt-5.4 has pricing");

    // 7d: only 2d-ago message (1M input tokens)
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last7Days,
        })
        .unwrap();
    let (s7, m7) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::Last7Days,
            summary,
            monthly_summary,
        } => Some((summary, monthly_summary)),
        _ => None,
    })
    .await;
    assert_eq!(s7.total_requests, 1);
    assert_eq!(s7.total_usage.input_tokens, 1_000_000);
    assert!((s7.total_cost_usd - unit_cost_1m).abs() < 1e-9);
    let m7 = m7.expect("monthly_summary populated for sidebar meter");
    assert_eq!(m7.total_requests, 2);
    assert_eq!(m7.total_usage.input_tokens, 3_000_000);
    assert!((m7.total_cost_usd - 3.0 * unit_cost_1m).abs() < 1e-9);

    // 30d: 2d + 15d messages (3M input tokens)
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last30Days,
        })
        .unwrap();
    let (s30, m30) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::Last30Days,
            summary,
            monthly_summary,
        } => Some((summary, monthly_summary)),
        _ => None,
    })
    .await;
    assert_eq!(s30.total_requests, 2);
    assert_eq!(s30.total_usage.input_tokens, 3_000_000);
    assert!((s30.total_cost_usd - 3.0 * unit_cost_1m).abs() < 1e-9);
    assert_eq!(m30.expect("monthly_summary"), s30);

    // All: 2d + 15d + 60d messages (7M input tokens), while monthly stays 3M
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let (s_all, m_all) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            monthly_summary,
        } => Some((summary, monthly_summary)),
        _ => None,
    })
    .await;
    assert_eq!(s_all.total_requests, 3);
    assert_eq!(s_all.total_usage.input_tokens, 7_000_000);
    assert!((s_all.total_cost_usd - 7.0 * unit_cost_1m).abs() < 1e-9);
    assert_eq!(m_all.expect("monthly_summary"), s30);

    drop(handle);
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
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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
