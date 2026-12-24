use super::conversations::{
    handle_create_conversation, handle_fork_conversation, handle_select_conversation,
    handle_switch_branch,
};
use super::costs::handle_update_monthly_budget;
use super::dispatch::dispatch_command;
use super::import_export::{resolve_export_path, write_generated_file};
use super::mcp::handle_set_tool_always_allow;
use super::preferences::{
    PREFERENCES_SETTING_KEY, UNREADABLE_PREFERENCES_BACKUP_KEY, load_preferences, read_preferences,
    write_preferences,
};
use super::providers::{ProviderCacheKey, resolve_preset_for_config, select_provider_config};
use super::settings::{
    handle_delete_prompt_template, handle_record_prompt_template_use,
    handle_save_preferences_snapshot, handle_save_prompt_template,
};
use super::tree_cache::reconcile_orphaned_streaming_messages;
use super::turns::{SendMessageParams, handle_send_message, resolve_cancelled_usage};
use super::*;
use shale_core::{
    AssistantPreset, Conversation, ConversationTree, ExportFormat, Folder, Message, MessageId,
    MessageStatus, ModelParams, PresetId, PromptTemplate, ProviderConfig, SearchIndexStatus,
    TokenUsage, WindowId,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Mutex as AsyncMutex, watch};

#[test]
fn resolve_preset_matches_by_keychain_slug_url_and_display_name() {
    // Match via `provider:<slug>` even when base_url is customized (e.g. proxy or loopback).
    let groq_proxy = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "My Fast Gateway".into(),
        base_url: "http://127.0.0.1:8787/v1".into(),
        enabled: true,
        keychain_account: "provider:groq".into(),
    };
    let preset = resolve_preset_for_config(&groq_proxy).expect("match by keychain slug");
    assert_eq!(preset.id, "groq");
    assert_eq!(preset.api_key_env_hint, "GROQ_API_KEY");

    // Match via base_url when keychain_account is custom.
    let deepseek_by_url = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Custom Label".into(),
        base_url: "https://api.deepseek.com/v1".into(),
        enabled: true,
        keychain_account: "custom:ds".into(),
    };
    let ds_preset = resolve_preset_for_config(&deepseek_by_url).expect("match by base_url");
    assert_eq!(ds_preset.id, "deepseek");
    assert_eq!(ds_preset.api_key_env_hint, "DEEPSEEK_API_KEY");
}

#[test]
fn generated_name_rejected_by_the_file_system_falls_back_to_ascii_491() {
    let dir = tempfile::tempdir().unwrap();
    // Too long for every file system, which stands in for any rejected name.
    let rejected = dir.path().join(format!("{}-notes.md", "語".repeat(300)));
    for expected in ["notes.md", "notes (2).md"] {
        let written = write_generated_file(&rejected, "conversation", b"text").unwrap();
        assert_eq!(written, dir.path().join(expected));
    }
    let rejected = dir.path().join(format!("{}.py", "語".repeat(300)));
    let written = write_generated_file(&rejected, "artifact", b"text").unwrap();
    assert_eq!(written, dir.path().join("artifact.py"));

    // A problem with the target itself is still reported.
    let folder = dir.path().join("folder.md");
    std::fs::create_dir(&folder).unwrap();
    assert!(write_generated_file(&folder, "conversation", b"text").is_err());
}

#[test]
fn resolve_export_path_roots_relative_paths_and_blocks_traversal() {
    let base = std::env::temp_dir().join("shale-exports-test");

    let bare = resolve_export_path(
        "conversation.md",
        "My Chat",
        ExportFormat::Markdown,
        Some(&base),
    )
    .expect("bare relative path resolves under base dir");
    assert_eq!(bare, base.join("conversation.md"));

    let synthesized = resolve_export_path(
        "",
        "Rust Async: Pin<T> & Unpin!",
        ExportFormat::Json,
        Some(&base),
    )
    .expect("empty path synthesizes sanitized filename");
    assert_eq!(synthesized, base.join("rust-async-pint-&-unpin!.json"));

    let abs_target = std::env::temp_dir().join("shale-export-abs.md");
    let abs = resolve_export_path(
        &abs_target.to_string_lossy(),
        "Ignored",
        ExportFormat::Markdown,
        Some(&base),
    )
    .expect("absolute path preserved");
    assert_eq!(abs, abs_target);

    assert!(
        resolve_export_path("../escape.md", "Title", ExportFormat::Markdown, Some(&base)).is_err()
    );
    assert!(
        resolve_export_path("bad\0name.md", "Title", ExportFormat::Markdown, Some(&base)).is_err()
    );
}

#[test]
fn resolve_cancelled_usage_estimates_partial_output_and_preserves_provider_usage() {
    let conv_id = ConversationId::new();
    let mut msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "This is a partially streamed assistant response that was cancelled mid-stream.",
        MessageStatus::Cancelled,
    );
    msg.reasoning = Some("Let me break down the problem step by step.".into());

    // 1) No provider usage -> estimates output + reasoning tokens.
    let est = resolve_cancelled_usage(None, &msg).expect("should estimate partial usage");
    assert_eq!(est.input_tokens, 0);
    assert!(est.output_tokens > 0);
    assert!(est.reasoning_tokens > 0);
    assert!(est.output_tokens >= est.reasoning_tokens);

    // 2) Provider sent input tokens early with output_tokens == 0 (e.g. Anthropic message_start).
    let partial_provider = TokenUsage {
        input_tokens: 180,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 40,
        cache_creation_tokens: 0,
    };
    let filled = resolve_cancelled_usage(Some(partial_provider), &msg).expect("should fill output");
    assert_eq!(filled.input_tokens, 180);
    assert_eq!(filled.cached_tokens, 40);
    assert_eq!(filled.output_tokens, est.output_tokens);
    assert_eq!(filled.reasoning_tokens, est.reasoning_tokens);

    // 3) Provider already sent non-zero output_tokens -> preserved verbatim.
    let exact_provider = TokenUsage {
        input_tokens: 180,
        output_tokens: 99,
        reasoning_tokens: 12,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    };
    assert_eq!(
        resolve_cancelled_usage(Some(exact_provider), &msg),
        Some(exact_provider)
    );

    // 4) Cancelled before any text or reasoning arrived -> returns None.
    let empty = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "",
        MessageStatus::Cancelled,
    );
    assert_eq!(resolve_cancelled_usage(None, &empty), None);
}

#[test]
fn select_provider_config_default_kind_is_deterministic() {
    for &kind in ProviderKind::ALL {
        let (k1, cfg1) = select_provider_config(&[], None, kind).expect("default fallback config");
        let (k2, cfg2) = select_provider_config(&[], None, kind).expect("default fallback config");
        assert_eq!(k1, ProviderCacheKey::DefaultKind(kind));
        assert_eq!(k1, k2);
        assert_eq!(
            cfg1, cfg2,
            "DefaultKind fallback config must be deterministic so cache lookups hit"
        );
    }
}

pub(super) fn test_engine_state() -> (Arc<EngineState>, mpsc::UnboundedReceiver<CoreEvent>) {
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store");
    test_engine_state_with_store(store, secrets)
}

fn test_engine_state_with_store(
    store: Store,
    secrets: Arc<dyn SecretStore>,
) -> (Arc<EngineState>, mpsc::UnboundedReceiver<CoreEvent>) {
    let store = Arc::new(store);
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (event_broadcast_tx, _) = broadcast::channel(64);
    let state = Arc::new(EngineState {
        store,
        secrets,
        mcp: Arc::new(McpManager::new()),
        event_tx,
        event_broadcast_tx,
        config: EngineConfig::default(),
        shutdown: CancellationToken::new(),
        streams: Mutex::new(StreamRegistry::new()),
        tree_cache: Mutex::new(TreeCache::new(MAX_CACHED_TREES)),
        after_tree_load_hook: Mutex::new(None),
        lanes: Arc::new(KeyedLaneMap::new()),
        background_tasks: Mutex::new(BackgroundTaskRegistry::new()),
        active_background_task_count: Arc::new(AtomicUsize::new(0)),
        search: SearchCoordinator::new(),
        selection_seq: AtomicU64::new(0),
        active_arenas: Mutex::new(HashMap::new()),
        active_arena_count: Arc::new(AtomicUsize::new(0)),
        active_quick_ask: Mutex::new(None),
        model_catalog: Mutex::new(HashMap::new()),
        model_catalog_by_provider: Mutex::new(HashMap::new()),
        provider_cache: Mutex::new(ProviderClientCache::default()),
        http_client_pool: Arc::new(HttpClientPool::new()),
        saved_always_allow: Mutex::new(Vec::new()),
        preferences: Mutex::new(AppPreferences::default()),
        preferences_loaded: AtomicBool::new(false),
        manually_renamed_conversations: Mutex::new(HashSet::new()),
        budget_alert_state: Mutex::new(BudgetAlertState::default()),
        active_cost_period: Mutex::new(CostPeriod::Last30Days),
        cost_cache: Mutex::new(None),
        rss_bytes: Arc::new(AtomicU64::new(0)),
    });
    (state, event_rx)
}

#[test]
fn finalize_stream_and_emit_updates_cache_before_clearing_active_and_emitting() {
    let (state, mut event_rx) = test_engine_state();
    let conv = Conversation::new("Stream Race Test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user_msg = Message::user(conv_id, None, "Hello");
    let user_id = tree.insert_message(user_msg).expect("insert user");
    let asst_streaming = Message::assistant(
        conv_id,
        Some(user_id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    let asst_id = tree
        .insert_message(asst_streaming.clone())
        .expect("insert streaming assistant");
    state.cache_tree(tree);

    let suppress = Arc::new(AtomicBool::new(false));
    let (done_tx, _done_rx) = watch::channel(false);
    state.register_conversation_stream(
        conv_id,
        asst_id,
        CancellationToken::new(),
        done_tx,
        Arc::clone(&suppress),
        Arc::new(AsyncMutex::new(())),
    );

    let mut terminal_snapshot = asst_streaming;
    terminal_snapshot.content = "Final complete answer".into();
    terminal_snapshot.status = MessageStatus::Complete;

    // Hold `tree_cache` while another thread runs `finalize_stream_and_emit`.
    // Because `finalize_stream_and_emit` must update `tree_cache` BEFORE removing
    // `reg.active` and emitting `StreamFinished`, no event may be emitted and
    // `streams` must remain locked until `tree_cache` is released.
    let cache_guard = state.tree_cache.lock().expect("lock tree_cache");
    let state_bg = Arc::clone(&state);
    let suppress_bg = Arc::clone(&suppress);
    let handle = std::thread::spawn(move || {
        state_bg.finalize_stream_and_emit(
            conv_id,
            asst_id,
            &suppress_bg,
            &terminal_snapshot,
            CoreEvent::StreamFinished {
                conversation_id: conv_id,
                message_id: asst_id,
                status: MessageStatus::Complete,
                usage: None,
                latency: None,
            },
        )
    });

    std::thread::sleep(Duration::from_millis(30));
    assert!(
        event_rx.try_recv().is_err(),
        "StreamFinished must not be emitted before tree_cache is updated"
    );
    assert!(
        state.streams.try_lock().is_err(),
        "streams lock must still be held while awaiting tree_cache update"
    );

    drop(cache_guard);
    let emitted = handle.join().expect("join finalize thread");
    assert!(emitted);

    let ev = event_rx
        .try_recv()
        .expect("StreamFinished must be emitted once tree_cache is updated");
    assert!(matches!(
        ev,
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id == asst_id
    ));
    assert!(
        !state
            .streams
            .lock()
            .expect("lock streams")
            .active
            .contains_key(&conv_id),
        "active stream must be removed after finalization"
    );

    let (cached_tree, _epoch) = state.take_cached_tree(conv_id);
    let cached_msg = cached_tree
        .expect("tree must remain cached")
        .get(asst_id)
        .expect("assistant message in cache")
        .clone();
    assert_eq!(cached_msg.status, MessageStatus::Complete);
    assert_eq!(cached_msg.content, "Final complete answer");

    // Suppressed finalization must remove active stream, skip cache update, and emit nothing.
    let mut suppressed_tree = ConversationTree::new(Conversation::new("Suppressed"));
    let sup_conv_id = suppressed_tree.conversation().id;
    let sup_asst = Message::assistant(
        sup_conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    let sup_asst_id = suppressed_tree
        .insert_message(sup_asst.clone())
        .expect("insert suppressed assistant");
    state.cache_tree(suppressed_tree);

    let sup_flag = Arc::new(AtomicBool::new(true));
    let (done_tx2, _done_rx2) = watch::channel(false);
    state.register_conversation_stream(
        sup_conv_id,
        sup_asst_id,
        CancellationToken::new(),
        done_tx2,
        Arc::clone(&sup_flag),
        Arc::new(AsyncMutex::new(())),
    );
    let mut sup_terminal = sup_asst;
    sup_terminal.status = MessageStatus::Complete;
    sup_terminal.content = "Should not be cached".into();
    let sup_emitted = state.finalize_stream_and_emit(
        sup_conv_id,
        sup_asst_id,
        &sup_flag,
        &sup_terminal,
        CoreEvent::StreamFinished {
            conversation_id: sup_conv_id,
            message_id: sup_asst_id,
            status: MessageStatus::Complete,
            usage: None,
            latency: None,
        },
    );
    assert!(!sup_emitted);
    assert!(event_rx.try_recv().is_err());
    assert!(
        !state
            .streams
            .lock()
            .expect("lock streams")
            .active
            .contains_key(&sup_conv_id)
    );
    let (sup_cached, _) = state.take_cached_tree(sup_conv_id);
    assert_eq!(
        sup_cached
            .expect("suppressed tree present")
            .get(sup_asst_id)
            .expect("msg present")
            .status,
        MessageStatus::Streaming
    );
}

#[tokio::test]
async fn create_and_fork_conversation_respect_tree_cache_epoch_guards() {
    let (state, _event_rx) = test_engine_state();
    let folder = Folder::new("Temp Folder", 0);
    let folder_id = folder.id;
    state.store.create_folder(&folder).expect("create folder");

    let preset = AssistantPreset {
        id: PresetId::new(),
        name: "Temp Preset".into(),
        description: String::new(),
        icon: "sparkles".into(),
        system_prompt: "You are helpful.".into(),
        default_provider: None,
        default_model: None,
        default_params: ModelParams::default(),
        enabled_mcp_servers: Vec::new(),
        hotkey_slot: None,
    };
    let preset_id = preset.id;
    state.store.upsert_preset(&preset).expect("upsert preset");

    // 1. Fresh epoch: handle_create_conversation caches the created tree.
    let mut conv = Conversation::new("Fresh Create");
    conv.folder_id = Some(folder_id);
    conv.preset_id = Some(preset_id);
    let conv_id = conv.id;
    handle_create_conversation(&state, conv).await;
    let cached = state
        .cached_tree_clone(conv_id)
        .expect("fresh create should populate tree_cache");
    assert_eq!(cached.conversation().folder_id, Some(folder_id));
    assert_eq!(cached.conversation().preset_id, Some(preset_id));

    // 2. Stale epoch (concurrent DeleteFolder): cache_tree_if_fresh refuses stale insert.
    let epoch_before_folder_delete = state.tree_cache_epoch();
    state.clear_cached_folder(folder_id);
    let mut stale_created = Conversation::new("Stale Create");
    stale_created.folder_id = Some(folder_id);
    let stale_created_id = stale_created.id;
    state.cache_tree_if_fresh(
        ConversationTree::new(stale_created),
        epoch_before_folder_delete,
    );
    assert!(
        state.cached_tree_clone(stale_created_id).is_none(),
        "stale created tree with deleted folder_id must not enter tree_cache"
    );

    // 3. Stale epoch (concurrent DeletePreset): cache_tree_if_fresh refuses stale fork insert.
    let epoch_before_preset_delete = state.tree_cache_epoch();
    state.clear_cached_preset(preset_id);
    let mut stale_forked = Conversation::new("Stale Fork");
    stale_forked.preset_id = Some(preset_id);
    let stale_forked_id = stale_forked.id;
    state.cache_tree_if_fresh(
        ConversationTree::new(stale_forked),
        epoch_before_preset_delete,
    );
    assert!(
        state.cached_tree_clone(stale_forked_id).is_none(),
        "stale forked tree with deleted preset_id must not enter tree_cache"
    );

    // 4. Fresh epoch: handle_fork_conversation caches the forked tree.
    let mut src_conv = Conversation::new("Source Chat");
    src_conv.folder_id = Some(folder_id);
    let src_id = src_conv.id;
    let mut src_tree = ConversationTree::new(src_conv);
    let u_id = src_tree
        .insert_message(Message::user(src_id, None, "Pivot"))
        .expect("insert pivot");
    state.store.save_tree(&src_tree).expect("save source tree");
    state.cache_tree(src_tree);

    handle_fork_conversation(&state, src_id, u_id, Some("Forked Chat".into())).await;
    let forked_id = state
        .store
        .list_conversations()
        .expect("list convs")
        .into_iter()
        .find(|c| c.title == "Forked Chat")
        .expect("forked conversation persisted")
        .id;
    assert!(
        state.cached_tree_clone(forked_id).is_some(),
        "fresh fork should populate tree_cache"
    );
}

#[tokio::test]
async fn prompt_template_handlers_persist_and_emit_events() {
    let (state, mut event_rx) = test_engine_state();

    let custom = PromptTemplate::new(
        "/release",
        "Release Notes",
        "Summarize changes for {{version|default=v1.0}} on {{date}}.",
    );
    handle_save_prompt_template(&state, custom).await;

    let ev = event_rx.recv().await.expect("PromptTemplatesUpdated");
    match ev {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            assert!(templates.iter().any(|t| t.command == "/release"));
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }

    handle_record_prompt_template_use(&state, "/release".into()).await;
    let ev = event_rx
        .recv()
        .await
        .expect("PromptTemplatesUpdated after use");
    match ev {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            let rel = templates
                .iter()
                .find(|t| t.command == "/release")
                .expect("/release present");
            assert_eq!(rel.use_count, 1);
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }

    handle_delete_prompt_template(&state, "/release".into()).await;
    let ev = event_rx
        .recv()
        .await
        .expect("PromptTemplatesUpdated after delete");
    match ev {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            assert!(templates.iter().all(|t| t.command != "/release"));
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }
}

/// A stored blob with one value from a newer build next to settings worth keeping.
const PARTLY_UNREADABLE_PREFERENCES: &str = r#"{"is_dark":false,"monthly_budget_usd":500.0,"always_allow_tools":["s::t"],"active_provider":"some_future_provider"}"#;

fn drain_events(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> Vec<CoreEvent> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn loaded_preferences(events: &[CoreEvent]) -> Option<&AppPreferences> {
    events.iter().rev().find_map(|ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } => Some(preferences),
        _ => None,
    })
}

fn has_warning(events: &[CoreEvent], expected_title: &str) -> bool {
    events.iter().any(|ev| {
        matches!(ev, CoreEvent::Notification { level: NotificationLevel::Warning, title, .. }
            if title == expected_title)
    })
}

#[tokio::test]
async fn partly_unreadable_preferences_are_recovered_and_backed_up_before_replacement() {
    let (state, mut event_rx) = test_engine_state();
    let stored = |key: &str| state.store.get_setting(key).expect("read setting");
    state
        .store
        .set_setting(PREFERENCES_SETTING_KEY, PARTLY_UNREADABLE_PREFERENCES)
        .expect("seed preferences");

    assert!(load_preferences(&state).await);
    let events = drain_events(&mut event_rx);
    let mut prefs = loaded_preferences(&events).expect("loaded").clone();
    assert!((prefs.monthly_budget_usd - 500.0).abs() < 1e-9);
    assert_eq!(prefs.always_allow_tools, vec!["s::t"]);
    assert!(!prefs.is_dark);
    assert!(has_warning(&events, "Some Settings Could Not Be Read"));
    assert!((state.current_preferences().monthly_budget_usd - 500.0).abs() < 1e-9);

    // Loading alone changes nothing on disk.
    assert_eq!(
        stored(PREFERENCES_SETTING_KEY).as_deref(),
        Some(PARTLY_UNREADABLE_PREFERENCES)
    );
    assert_eq!(stored(UNREADABLE_PREFERENCES_BACKUP_KEY), None);

    // The first edit replaces the blob and keeps the original; the next one leaves it alone.
    for collapsed in [true, false] {
        prefs.sidebar_collapsed = collapsed;
        handle_save_preferences_snapshot(&state, prefs.clone(), true).await;
        let saved = read_preferences(&state.store).unwrap().expect("saved");
        assert!(saved.unreadable_fields.is_empty());
        assert_eq!(saved.preferences, prefs);
        assert_eq!(
            stored(UNREADABLE_PREFERENCES_BACKUP_KEY).as_deref(),
            Some(PARTLY_UNREADABLE_PREFERENCES)
        );
    }
}

#[tokio::test]
async fn tool_grant_update_keeps_other_settings_of_a_partly_unreadable_blob() {
    let (state, _event_rx) = test_engine_state();
    state
        .store
        .set_setting(PREFERENCES_SETTING_KEY, PARTLY_UNREADABLE_PREFERENCES)
        .expect("seed preferences");
    state
        .mcp
        .upsert_server(shale_core::McpServerConfig {
            id: "s".into(),
            name: "s".into(),
            transport: shale_core::McpTransport::Stdio {
                command: "unused".into(),
                args: Vec::new(),
                env: Default::default(),
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .await;

    handle_set_tool_always_allow(&state, "s".into(), "t".into(), false).await;

    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!(saved.preferences.always_allow_tools.is_empty());
    assert!((saved.preferences.monthly_budget_usd - 500.0).abs() < 1e-9);
    assert_eq!(
        state
            .store
            .get_setting(UNREADABLE_PREFERENCES_BACKUP_KEY)
            .unwrap()
            .as_deref(),
        Some(PARTLY_UNREADABLE_PREFERENCES)
    );
}

#[tokio::test]
async fn preferences_are_not_overwritten_before_they_were_loaded() {
    let (state, mut event_rx) = test_engine_state();
    let original = AppPreferences {
        monthly_budget_usd: 500.0,
        always_allow_tools: vec!["s::t".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");

    // The UI toggled something while it still showed defaults.
    let from_defaults = AppPreferences {
        sidebar_collapsed: true,
        ..AppPreferences::default()
    };
    handle_save_preferences_snapshot(&state, from_defaults, false).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, original);
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), Some(&original));
    assert!(has_warning(&events, "Setting Not Saved"));
}

#[tokio::test]
async fn budget_update_before_the_load_edits_the_stored_preferences() {
    let (state, _event_rx) = test_engine_state();
    let original = AppPreferences {
        always_allow_tools: vec!["s::t".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");

    handle_update_monthly_budget(&state, 75.0, None, None).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(
        saved.preferences,
        AppPreferences {
            monthly_budget_usd: 75.0,
            ..original
        }
    );
}

/// Waits until the work queued on the Preferences lane so far is done.
async fn finish_preferences_lane(state: &Arc<EngineState>) {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = done_tx.send(());
    });
    tokio::time::timeout(Duration::from_secs(10), done_rx)
        .await
        .expect("preferences lane is stuck")
        .expect("preferences lane dropped the task");
}

/// The budget controls send all three budget settings, so before the load two of them are
/// defaults that the user never chose.
#[tokio::test]
async fn budget_command_before_the_load_does_not_save_the_defaults_it_carries() {
    let (state, mut event_rx) = test_engine_state();
    let original = AppPreferences {
        monthly_budget_usd: 500.0,
        confirm_over_budget_send: true,
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    let update = || AppCommand::UpdateMonthlyBudget {
        monthly_budget_usd: 25.0,
        warning_pct: Some(90.0),
        confirm_over_budget: Some(false),
    };

    dispatch_command(&state, update());
    finish_preferences_lane(&state).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, original);
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), Some(&original));
    assert!(has_warning(&events, "Setting Not Saved"));

    // Now the windows know the stored values, so the same command is what the user means.
    dispatch_command(&state, update());
    finish_preferences_lane(&state).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!((saved.preferences.monthly_budget_usd - 25.0).abs() < 1e-9);
    assert!(!saved.preferences.confirm_over_budget_send);
}

#[tokio::test]
async fn preference_change_in_a_window_without_the_stored_settings_changes_only_itself() {
    let (state, mut event_rx) = test_engine_state();
    let original = AppPreferences {
        monthly_budget_usd: 500.0,
        confirm_over_budget_send: true,
        always_allow_tools: vec!["s::t".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    assert!(load_preferences(&state).await);

    // A second window opens and its sidebar is toggled before it is told the settings.
    let defaults = AppPreferences::default();
    dispatch_command(
        &state,
        AppCommand::SavePreferenceChanges {
            states: vec![
                defaults.clone(),
                AppPreferences {
                    sidebar_collapsed: !defaults.sidebar_collapsed,
                    ..defaults.clone()
                },
            ],
        },
    );
    dispatch_command(&state, AppCommand::SyncWindowState);
    finish_preferences_lane(&state).await;

    let expected = AppPreferences {
        sidebar_collapsed: !defaults.sidebar_collapsed,
        ..original
    };
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, expected);
    // The last settings the window hears of include the change.
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), Some(&expected));
}

/// A change that was refused because the settings could not be read is saved when it is made
/// again, both in a window that never got the stored settings and in one that has them.
#[tokio::test]
async fn refused_preference_change_is_saved_when_it_is_repeated() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("settings.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
    let (state, mut event_rx) = test_engine_state_with_store(store, secrets);
    let with_budget = |monthly_budget_usd| AppPreferences {
        monthly_budget_usd,
        ..AppPreferences::default()
    };
    let original = AppPreferences {
        confirm_over_budget_send: true,
        ..with_budget(300.0)
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    let database = rusqlite::Connection::open(&db_path).expect("second connection");
    let hide = "ALTER TABLE app_settings RENAME TO hidden_settings;";
    let restore = "ALTER TABLE hidden_settings RENAME TO app_settings;";
    let refused = |events: &[CoreEvent]| {
        has_warning(events, "Setting Not Saved")
            && events
                .iter()
                .any(|event| matches!(event, CoreEvent::PreferencesNotSaved))
    };

    // The settings cannot be read at startup, so the window shows defaults.
    database.execute_batch(hide).expect("hide settings");
    let change = || AppCommand::SavePreferenceChanges {
        states: vec![AppPreferences::default(), with_budget(500.0)],
    };
    dispatch_command(&state, change());
    finish_preferences_lane(&state).await;
    let events = drain_events(&mut event_rx);
    assert!(refused(&events));
    assert_eq!(loaded_preferences(&events), None);

    database.execute_batch(restore).expect("restore settings");
    dispatch_command(&state, change());
    finish_preferences_lane(&state).await;
    let expected = AppPreferences {
        monthly_budget_usd: 500.0,
        ..original
    };
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, expected);
    let events = drain_events(&mut event_rx);
    assert!(!refused(&events));
    assert_eq!(loaded_preferences(&events), Some(&expected));

    // Now the window has the stored settings, and they become unreadable again.
    let change = || AppCommand::UpdateMonthlyBudget {
        monthly_budget_usd: 600.0,
        warning_pct: None,
        confirm_over_budget: None,
    };
    database.execute_batch(hide).expect("hide settings");
    dispatch_command(&state, change());
    finish_preferences_lane(&state).await;
    let events = drain_events(&mut event_rx);
    assert!(refused(&events));
    // The window goes back to showing what is stored.
    assert_eq!(loaded_preferences(&events), Some(&expected));

    database.execute_batch(restore).expect("restore settings");
    dispatch_command(&state, change());
    finish_preferences_lane(&state).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!((saved.preferences.monthly_budget_usd - 600.0).abs() < 1e-9);
}

#[tokio::test]
async fn budget_change_does_not_restore_a_grant_revoked_since_the_load() {
    let (state, _event_rx) = test_engine_state();
    let original = AppPreferences {
        always_allow_tools: vec!["srv::danger_tool".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    assert!(load_preferences(&state).await);

    handle_set_tool_always_allow(&state, "srv".into(), "danger_tool".into(), false).await;
    assert!(state.current_preferences().always_allow_tools.is_empty());
    handle_update_monthly_budget(&state, 42.0, None, None).await;

    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!(saved.preferences.always_allow_tools.is_empty());
    assert!((saved.preferences.monthly_budget_usd - 42.0).abs() < 1e-9);
}

/// While the settings cannot be read, nothing is saved, the user is told, and no window is
/// handed a grant that was just withdrawn. Once they can be read again, the row that still
/// lists the grant does not bring it back either.
#[tokio::test]
async fn unreadable_settings_storage_never_restores_a_revoked_grant() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("settings.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
    let (state, mut event_rx) = test_engine_state_with_store(store, secrets);
    let original = AppPreferences {
        always_allow_tools: vec!["srv::danger_tool".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    assert!(load_preferences(&state).await);
    drain_events(&mut event_rx);

    let database = rusqlite::Connection::open(&db_path).expect("second connection");
    database
        .execute_batch("ALTER TABLE app_settings RENAME TO hidden_settings;")
        .expect("hide settings");

    handle_set_tool_always_allow(&state, "srv".into(), "danger_tool".into(), false).await;
    let events = drain_events(&mut event_rx);
    let shown = loaded_preferences(&events).expect("windows are told");
    assert!(shown.always_allow_tools.is_empty());

    // A new window gets no settings instead of outdated ones.
    dispatch_command(&state, AppCommand::SyncWindowState);
    finish_preferences_lane(&state).await;
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), None);
    assert!(events.iter().any(|ev| matches!(
        ev,
        CoreEvent::Notification { level: NotificationLevel::Error, title, .. }
            if title == "Storage Error"
    )));

    handle_update_monthly_budget(&state, 42.0, None, None).await;
    assert!(has_warning(
        &drain_events(&mut event_rx),
        "Setting Not Saved"
    ));

    database
        .execute_batch("ALTER TABLE hidden_settings RENAME TO app_settings;")
        .expect("restore settings");
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, original);

    handle_update_monthly_budget(&state, 43.0, None, None).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!(saved.preferences.always_allow_tools.is_empty());
    assert!((saved.preferences.monthly_budget_usd - 43.0).abs() < 1e-9);
    assert!(state.mcp.always_allowed_canonical_keys().is_empty());
}

/// With no cached tree, a branch switch reads SQLite while a stream may be checkpointing. The
/// read must wait for that checkpoint, and must cache only persisted text so that the next
/// checkpoint appends to the right place.
#[tokio::test]
async fn switch_branch_on_cache_miss_waits_for_stream_checkpoint_and_caches_persisted_text() {
    let (state, mut event_rx) = test_engine_state();
    let conv = Conversation::new("Cache miss switch");
    let conv_id = conv.id;
    state.store.create_conversation(&conv).expect("create conv");
    let user = Message::user(conv_id, None, "Hello");
    state.store.insert_message(&user).expect("insert user");
    let reply = |status| {
        Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::OpenAiCompatible,
            "gpt-4.1",
            "",
            status,
        )
    };
    let old = reply(MessageStatus::Complete);
    let live = reply(MessageStatus::Streaming);
    state.store.insert_message(&old).expect("insert old");
    state.store.insert_message(&live).expect("insert live");
    state
        .store
        .set_active_leaf(conv_id, Some(live.id))
        .expect("set leaf");

    let persist_lock = Arc::new(AsyncMutex::new(()));
    let cancel = CancellationToken::new();
    let (done_tx, _done_rx) = watch::channel(false);
    state.register_conversation_stream(
        conv_id,
        live.id,
        cancel.clone(),
        done_tx,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&persist_lock),
    );
    state.record_stream_delta_and_emit(conv_id, live.id, "saved".into(), None);

    // Start the switch in the middle of a checkpoint that has not reached SQLite yet.
    let checkpoint = persist_lock.lock().await;
    let switching_state = Arc::clone(&state);
    let switch = tokio::spawn(async move {
        handle_switch_branch(&switching_state, conv_id, live.id, -1).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !switch.is_finished(),
        "the switch must wait for the checkpoint"
    );
    state
        .store
        .append_message_content(live.id, "saved", None)
        .expect("checkpoint");
    state.mark_stream_persisted(conv_id, live.id, "saved".len(), 0);
    state.append_cached_message_content(conv_id, live.id, "saved", None);
    state.record_stream_delta_and_emit(conv_id, live.id, " buffered".into(), None);
    drop(checkpoint);
    switch.await.expect("switch task");

    assert!(!cancel.is_cancelled());
    let cached = state.cached_tree_clone(conv_id).expect("tree is cached");
    assert_eq!(cached.conversation().active_leaf, Some(old.id));
    assert_eq!(cached.get(live.id).expect("live").content, "saved");

    let emitted = std::iter::from_fn(|| event_rx.try_recv().ok())
        .find_map(|event| match event {
            CoreEvent::ConversationLoaded { tree } => Some(tree),
            _ => None,
        })
        .expect("ConversationLoaded emitted");
    assert_eq!(emitted.conversation().active_leaf, Some(old.id));
    assert_eq!(
        emitted.get(live.id).expect("live").content,
        "saved buffered"
    );
}

#[test]
fn embedding_endpoint_shares_the_key_of_the_provider_it_resolves_to() {
    use super::knowledge::embedding_endpoint_matches_provider as matches;

    // Either side may omit `/v1`, include `/embeddings`, or differ in case.
    assert!(matches(
        "https://api.openai.com",
        "https://api.openai.com/v1"
    ));
    assert!(matches("http://127.0.0.1:1234/v1", "http://127.0.0.1:1234"));
    assert!(matches(
        "https://API.openai.com/v1/embeddings/",
        "https://api.openai.com/v1"
    ));
    assert!(matches(
        "https://gw.example.com/embeddings",
        "https://gw.example.com"
    ));

    // A key must never reach a different host, port, or path.
    assert!(!matches(
        "https://api.openai.com.evil.example/v1",
        "https://api.openai.com/v1"
    ));
    assert!(!matches(
        "http://127.0.0.1:11434",
        "http://127.0.0.1:1234/v1"
    ));
    assert!(!matches(
        "https://gw.example.com/team-a/v1",
        "https://gw.example.com/team-b/v1"
    ));
    assert!(!matches("https://api.openai.com/v1", ""));
}

#[test]
fn search_coordinator_isolates_windows_and_coalesces_per_window() {
    let (state, mut event_rx) = test_engine_state();
    let win_a = WindowId::new();
    let win_b = WindowId::new();

    // Interleave A1, B1, A2 before the worker pops any request.
    // A2 must coalesce A1 within Window A, while B1 remains intact for Window B.
    state.enqueue_search(win_a, 1, "alpha".into(), 50);
    state.enqueue_search(win_b, 1, "beta".into(), 50);
    state.enqueue_search(win_a, 2, "alpha2".into(), 50);

    // An out-of-order stale A1 arriving after A2 must be dropped immediately.
    state.enqueue_search(win_a, 1, "alpha_stale".into(), 50);

    let first = state.take_next_search().expect("first search");
    assert_eq!(first.window_id, win_a);
    assert_eq!(first.request_seq, 2);
    assert_eq!(first.query, "alpha2");

    // While A2 is in-flight, B2 arriving for Window B must NOT invalidate A2.
    state.enqueue_search(win_b, 2, "beta2".into(), 50);
    assert!(
        state.is_latest_search(first.window_id, first.engine_seq),
        "Window B's search must never cancel Window A's in-flight search"
    );
    state.emit_search_result_if_latest(
        first.window_id,
        first.request_seq,
        first.engine_seq,
        first.query.clone(),
        Vec::new(),
        3,
    );
    state.finish_in_flight_search(first.window_id);

    let second = state.take_next_search().expect("second search");
    assert_eq!(second.window_id, win_b);
    assert_eq!(second.request_seq, 2);
    assert_eq!(second.query, "beta2");

    // A new A3 arriving while B2 is in-flight must NOT invalidate B2.
    state.enqueue_search(win_a, 3, "alpha3".into(), 50);
    assert!(
        state.is_latest_search(second.window_id, second.engine_seq),
        "Window A's newer search must never cancel Window B's in-flight search"
    );
    state.emit_search_result_if_latest(
        second.window_id,
        second.request_seq,
        second.engine_seq,
        second.query.clone(),
        Vec::new(),
        4,
    );
    state.finish_in_flight_search(second.window_id);

    let third = state.take_next_search().expect("third search");
    assert_eq!(third.window_id, win_a);
    assert_eq!(third.request_seq, 3);
    assert_eq!(third.query, "alpha3");

    // A4 arriving while A3 is in-flight DOES supersede A3 within Window A.
    state.enqueue_search(win_a, 4, "alpha4".into(), 50);
    assert!(
        !state.is_latest_search(third.window_id, third.engine_seq),
        "newer query in the same window must supersede older in-flight query"
    );
    state.emit_search_result_if_latest(
        third.window_id,
        third.request_seq,
        third.engine_seq,
        third.query,
        Vec::new(),
        5,
    );
    state.finish_in_flight_search(third.window_id);

    let fourth = state.take_next_search().expect("fourth search");
    assert_eq!(fourth.window_id, win_a);
    assert_eq!(fourth.request_seq, 4);
    assert_eq!(fourth.query, "alpha4");
    state.emit_search_result_if_latest(
        fourth.window_id,
        fourth.request_seq,
        fourth.engine_seq,
        fourth.query,
        Vec::new(),
        6,
    );
    state.finish_in_flight_search(fourth.window_id);
    assert!(state.take_next_search().is_none());

    // Emitted events must be exactly A2, B2, A4 (never A1, B1, or A3).
    let mut emitted = Vec::new();
    while let Ok(ev) = event_rx.try_recv() {
        if let CoreEvent::SearchResults {
            window_id,
            request_seq,
            query,
            ..
        } = ev
        {
            emitted.push((window_id, request_seq, query));
        }
    }
    assert_eq!(
        emitted,
        vec![
            (win_a, 2, "alpha2".to_owned()),
            (win_b, 2, "beta2".to_owned()),
            (win_a, 4, "alpha4".to_owned()),
        ]
    );
}

#[test]
fn incomplete_search_results_follow_a_status_and_never_come_after_ready() {
    let (state, mut event_rx) = test_engine_state();
    let window_id = WindowId::new();
    let updating = SearchIndexStatus::Updating { percent: 40 };
    let mut events = move || {
        std::iter::from_fn(|| event_rx.try_recv().ok())
            .map(|event| match event {
                CoreEvent::SearchIndexStatusChanged { status } => Some(status),
                CoreEvent::SearchResults { .. } => None,
                other => panic!("unexpected event: {other:?}"),
            })
            .collect::<Vec<_>>()
    };

    // The search runs before the update has reported anything.
    state.enqueue_search(window_id, 1, "first".into(), 50);
    let first = state.take_next_search().expect("first search");
    state.emit_incomplete_search_result(first, 40, Vec::new(), 1);
    assert_eq!(events(), [Some(updating), None]);

    // A window opened now asks for the current state.
    state.resend_search_index_status();
    assert_eq!(events(), [Some(updating)]);

    // The update finishes while a search is running: it runs again.
    state.enqueue_search(window_id, 2, "second".into(), 50);
    let second = state.take_next_search().expect("second search");
    state.set_search_index_status(SearchIndexStatus::Ready);
    state.emit_incomplete_search_result(second, 99, Vec::new(), 1);
    assert_eq!(events(), [Some(SearchIndexStatus::Ready)]);
    let again = state.take_next_search().expect("repeated search");
    assert_eq!((again.request_seq, again.query.as_str()), (2, "second"));
}

const PARTIAL_REPLY: &str = "PARTIAL-";
const FULL_REPLY: &str = "PARTIAL-REST-OF-ANSWER";

/// A conversation whose reply is still streaming: SQLite and the stream registry hold
/// only [`PARTIAL_REPLY`], and the tree is not cached.
struct StreamingReply {
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    user_id: MessageId,
    streaming: Message,
    suppress: Arc<AtomicBool>,
}

impl StreamingReply {
    fn new(state: &Arc<EngineState>) -> Self {
        let mut tree = ConversationTree::new(Conversation::new("Racing Chat"));
        let conversation_id = tree.conversation().id;
        let user_id = tree
            .insert_message(Message::user(conversation_id, None, "First question"))
            .expect("insert user");
        let streaming = Message::assistant(
            conversation_id,
            Some(user_id),
            ProviderKind::OpenAiCompatible,
            "mock-model",
            PARTIAL_REPLY,
            MessageStatus::Streaming,
        );
        tree.insert_message(streaming.clone())
            .expect("insert streaming assistant");
        state.store.save_tree(&tree).expect("save tree");

        let suppress = Arc::new(AtomicBool::new(false));
        let (done_tx, _done_rx) = watch::channel(false);
        state.register_conversation_stream(
            conversation_id,
            streaming.id,
            CancellationToken::new(),
            done_tx,
            Arc::clone(&suppress),
            Arc::new(AsyncMutex::new(())),
        );
        state.record_stream_delta_and_emit(
            conversation_id,
            streaming.id,
            PARTIAL_REPLY.into(),
            None,
        );
        state.mark_stream_persisted(conversation_id, streaming.id, PARTIAL_REPLY.len(), 0);

        Self {
            state: Arc::clone(state),
            conversation_id,
            user_id,
            streaming,
            suppress,
        }
    }

    /// Finishes the stream in production order: SQLite first, then cache and registry.
    fn finish(self) {
        let mut finished = self.streaming;
        finished.content = FULL_REPLY.into();
        finished.status = MessageStatus::Complete;
        self.state
            .store
            .update_message(&finished)
            .expect("persist completed reply");
        assert!(self.state.finalize_stream_and_emit(
            self.conversation_id,
            finished.id,
            &self.suppress,
            &finished,
            CoreEvent::StreamFinished {
                conversation_id: self.conversation_id,
                message_id: finished.id,
                usage: None,
                latency: None,
                status: MessageStatus::Complete,
            },
        ));
    }

    /// Finishes the stream right after the next tree is read from SQLite.
    fn finish_after_next_tree_load(self) {
        let state = Arc::clone(&self.state);
        *state.after_tree_load_hook.lock().expect("lock hook") = Some(Box::new(|| self.finish()));
    }
}

fn assert_reply_complete(message: Option<&Message>, context: &str) {
    let message = message.expect("reply present");
    assert_eq!(message.status, MessageStatus::Complete, "{context}");
    assert_eq!(message.content, FULL_REPLY, "{context}");
}

/// Points the default OpenAI-compatible provider at a loopback server and returns the raw
/// bytes of the first chat request it receives.
async fn capture_next_chat_request(state: &Arc<EngineState>) -> tokio::task::JoinHandle<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock provider");
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = format!("http://{}/v1", listener.local_addr().expect("local addr"));
    config.enabled = true;
    state
        .store
        .upsert_provider_config(&config)
        .expect("save provider config");
    state
        .secrets
        .set(
            &config.keychain_account,
            &shale_core::SecretKey::new("test-key"),
        )
        .expect("save test key");

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept chat request");
        let mut received = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = socket.read(&mut chunk).await.expect("read chat request");
            received.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&received);
            let complete = text
                .split_once("\r\n\r\n")
                .is_some_and(|(_, body)| serde_json::from_str::<serde_json::Value>(body).is_ok());
            if complete || read == 0 {
                break;
            }
        }
        let body = "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write chat response");
        String::from_utf8(received).expect("utf-8 request")
    })
}

/// Sends a second message and checks that the finished first reply survives it, both in
/// SQLite and in the history sent to the provider.
async fn assert_next_send_keeps_reply(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    reply_id: MessageId,
    context: &str,
) {
    let request = capture_next_chat_request(state).await;
    handle_send_message(
        state,
        SendMessageParams {
            conversation_id,
            parent_id: Some(reply_id),
            content: "Second question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        },
    )
    .await;
    let request = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("provider request in time")
        .expect("mock provider task");
    assert!(
        request.contains(FULL_REPLY),
        "{context}: request history must contain the full reply, got {request}"
    );
    let stored = state
        .store
        .load_tree(conversation_id)
        .expect("reload conversation");
    assert_reply_complete(stored.get(reply_id), context);
}

/// Issue #481: a stream finishing around `SelectConversation`'s SQLite read must not leave
/// the `Streaming` snapshot in the cache.
#[tokio::test]
async fn select_cache_miss_racing_stream_finish_keeps_completed_reply() {
    #[derive(Debug, Clone, Copy)]
    enum Finish {
        BeforeLoad,
        BetweenLoadAndCacheInsert,
        AfterSelect,
    }

    for finish in [
        Finish::BeforeLoad,
        Finish::BetweenLoadAndCacheInsert,
        Finish::AfterSelect,
    ] {
        let context = format!("{finish:?}");
        let (state, _event_rx) = test_engine_state();
        let reply = StreamingReply::new(&state);
        let conversation_id = reply.conversation_id;
        let reply_id = reply.streaming.id;

        match finish {
            Finish::BeforeLoad => {
                reply.finish();
                handle_select_conversation(&state, conversation_id, 0).await;
            }
            Finish::BetweenLoadAndCacheInsert => {
                reply.finish_after_next_tree_load();
                handle_select_conversation(&state, conversation_id, 0).await;
            }
            Finish::AfterSelect => {
                handle_select_conversation(&state, conversation_id, 0).await;
                reply.finish();
            }
        }

        assert!(
            state
                .after_tree_load_hook
                .lock()
                .expect("lock hook")
                .is_none(),
            "{context}: the finish must have run"
        );
        if let Some(cached) = state.cached_tree_clone(conversation_id) {
            assert_reply_complete(cached.get(reply_id), &context);
        }
        assert_next_send_keeps_reply(&state, conversation_id, reply_id, &context).await;
    }
}

/// Issue #481: `ForkConversation` caches its source tree and had the same race.
#[tokio::test]
async fn fork_cache_miss_racing_stream_finish_keeps_completed_reply() {
    let (state, _event_rx) = test_engine_state();
    let reply = StreamingReply::new(&state);
    let conversation_id = reply.conversation_id;
    let reply_id = reply.streaming.id;
    let pivot_id = reply.user_id;
    reply.finish_after_next_tree_load();

    handle_fork_conversation(&state, conversation_id, pivot_id, None).await;

    assert!(
        state
            .after_tree_load_hook
            .lock()
            .expect("lock hook")
            .is_none(),
        "the finish must have run"
    );
    if let Some(cached) = state.cached_tree_clone(conversation_id) {
        assert_reply_complete(cached.get(reply_id), "fork source");
    }
    assert_next_send_keeps_reply(&state, conversation_id, reply_id, "fork").await;
}

/// Even when a stale tree is in the cache, Send and Stop must not cancel a reply that the
/// stream registry knows has finished.
#[tokio::test]
async fn reconciliation_restores_finished_reply_instead_of_cancelling_it() {
    for stop_first in [false, true] {
        let context = format!("stop_first={stop_first}");
        let (state, mut event_rx) = test_engine_state();
        let reply = StreamingReply::new(&state);
        let conversation_id = reply.conversation_id;
        let reply_id = reply.streaming.id;
        let stale = state.store.load_tree(conversation_id).expect("load tree");
        reply.finish();
        state.cache_tree(stale);

        if stop_first {
            reconcile_orphaned_streaming_messages(&state, conversation_id, None).await;
            while let Ok(event) = event_rx.try_recv() {
                assert!(
                    !matches!(
                        event,
                        CoreEvent::StreamFinished {
                            status: MessageStatus::Cancelled,
                            ..
                        }
                    ),
                    "{context}: a finished reply must not be reported as cancelled"
                );
            }
            let stored = state.store.load_tree(conversation_id).expect("reload");
            assert_reply_complete(stored.get(reply_id), &context);
        }
        assert_next_send_keeps_reply(&state, conversation_id, reply_id, &context).await;
    }
}

/// A tree changed by its own task (as in compaction) that loses the race must also evict the
/// older cached entry, which lacks the change already written to SQLite.
#[test]
fn rejected_tree_insert_drops_outdated_cache_entry() {
    let (state, _event_rx) = test_engine_state();
    let tree = ConversationTree::new(Conversation::new("Versioned"));
    let conversation_id = tree.conversation().id;
    state.cache_tree(tree.clone());

    // An unchanged conversation keeps its tree.
    let stamp = state.tree_cache_stamp(conversation_id);
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    assert!(state.cached_tree_clone(conversation_id).is_some());

    // A change to another conversation does not matter.
    state.append_cached_message_content(ConversationId::new(), MessageId::new(), "x", None);
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    assert!(state.cached_tree_clone(conversation_id).is_some());

    state.append_cached_message_content(conversation_id, MessageId::new(), "x", None);
    state.cache_loaded_tree_if_fresh(tree, stamp);
    assert!(state.cached_tree_clone(conversation_id).is_none());
}

/// Every user-facing stream must take its response-header deadline from
/// preferences, so a server that accepts and never answers ends each one.
#[tokio::test]
async fn silent_server_ends_chat_arena_and_quick_ask_at_the_preferred_header_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    let server = tokio::spawn(async move {
        // Hold every socket open without ever writing to it.
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });

    let (state, mut rx) = test_engine_state();
    let mut cfg = ProviderConfig::for_kind(ProviderKind::LmStudio);
    cfg.base_url = format!("http://{addr}/v1");
    cfg.enabled = true;
    state
        .store
        .upsert_provider_config(&cfg)
        .expect("save provider");
    // Below the range `sanitize` accepts, so that the test stays fast.
    state.set_cached_preferences(&AppPreferences {
        response_header_timeout_secs: 1,
        ..AppPreferences::default()
    });

    let conversation = Conversation::new("Silent server");
    let conversation_id = conversation.id;
    state
        .store
        .create_conversation(&conversation)
        .expect("create conversation");
    super::turns::handle_send_message(
        &state,
        super::turns::SendMessageParams {
            conversation_id,
            parent_id: None,
            content: "ping".into(),
            attachments: Vec::new(),
            provider_id: Some(cfg.id),
            provider: cfg.kind,
            model_id: "local".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        },
    )
    .await;
    super::arena::handle_run_arena(
        &state,
        "ping".into(),
        vec![shale_core::ArenaTarget {
            provider_id: Some(cfg.id),
            provider_kind: cfg.kind,
            model_id: "local".into(),
            params: ModelParams::default(),
        }],
    )
    .await;
    super::quick_ask::dispatch_run_quick_ask(
        &state,
        7,
        "ping".into(),
        Some(cfg.id),
        cfg.kind,
        "local".into(),
        ModelParams::default(),
    );

    let (mut chat, mut arena, mut quick_ask) = (None, None, None);
    tokio::time::timeout(Duration::from_secs(20), async {
        while chat.is_none() || arena.is_none() || quick_ask.is_none() {
            match rx.recv().await.expect("event channel open") {
                CoreEvent::StreamError { error, .. } => chat = Some(error),
                CoreEvent::ArenaColumnFinished { status, .. } => {
                    arena = Some(format!("{status:?}"))
                }
                CoreEvent::QuickAskError { error, .. } => quick_ask = Some(error),
                _ => {}
            }
        }
    })
    .await
    .expect("a stream ignored the preferred header deadline");
    for error in [chat, arena, quick_ask].into_iter().flatten() {
        assert!(
            error.contains("no response headers within 1s"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("Wait for a model server to respond")
                && error.contains("Settings → General"),
            "the error must say where to raise the limit: {error}"
        );
    }
    server.abort();
}
