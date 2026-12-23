use super::conversations::{handle_create_conversation, handle_fork_conversation};
use super::costs::handle_update_monthly_budget;
use super::import_export::resolve_export_path;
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
use super::turns::resolve_cancelled_usage;
use super::*;
use shale_core::{
    AssistantPreset, Conversation, ConversationTree, ExportFormat, Folder, Message, MessageStatus,
    ModelParams, PresetId, PromptTemplate, ProviderConfig, TokenUsage,
};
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
    assert_eq!(synthesized, base.join("rust-async-pint-unpin.json"));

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

fn test_engine_state() -> (Arc<EngineState>, mpsc::UnboundedReceiver<CoreEvent>) {
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (hotkey_daemon, _hotkey_rx) = crate::hotkey::HotkeyDaemon::new(Box::new(
        crate::hotkey::HeadlessBackend::for_platform(crate::hotkey::Platform::current()),
    ));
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
        hotkey_daemon: Arc::new(Mutex::new(hotkey_daemon)),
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
