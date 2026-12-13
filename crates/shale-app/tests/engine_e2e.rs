//! End-to-end integration tests for [`ShaleEngine`] wired against
//! `shale-store`, `shale-providers`, `shale-mcp`, and `shale-bench`'s local
//! OpenAI-compatible mock SSE server (`127.0.0.1:0`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine, seed_demo_data};
use shale_bench::{
    DEFAULT_SEED, MOCK_ARENA_MODELS, MockServerConfig, SeedConfig, expected_response_tokens,
    export_chatgpt_json, spawn_mock_server,
};
use shale_core::{
    AppCommand, ArenaTarget, CoreEvent, ExportFormat, MessageStatus, ModelParams,
    NotificationLevel, ProviderConfig, ProviderKind, SecretKey,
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
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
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
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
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
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[1].0.into(),
            params: ModelParams::default(),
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
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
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
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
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
