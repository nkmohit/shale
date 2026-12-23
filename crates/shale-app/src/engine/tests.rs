use super::conversations::{
    handle_create_conversation, handle_delete_message, handle_fork_conversation,
};
use super::import_export::resolve_export_path;
use super::providers::{ProviderCacheKey, resolve_preset_for_config, select_provider_config};
use super::settings::{
    handle_delete_prompt_template, handle_record_prompt_template_use, handle_save_prompt_template,
};
use super::titles::{derive_conversation_title, persist_refined_title};
use super::turns::resolve_cancelled_usage;
use super::*;
use shale_core::{
    AssistantPreset, Conversation, ConversationTree, ExportFormat, Folder, Message, MessageId,
    MessageStatus, ModelParams, PresetId, PromptTemplate, ProviderConfig, TokenUsage,
};
use shale_store::repo::TitleOrigin;
use std::sync::atomic::AtomicBool;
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

/// A prompt with two answers, persisted and cached; the second answer is the active leaf.
fn seed_two_answers(state: &Arc<EngineState>) -> (ConversationId, MessageId, [MessageId; 2]) {
    let mut tree = ConversationTree::new(Conversation::new("Delete message"));
    let conv_id = tree.conversation().id;
    let prompt_id = tree
        .insert_message(Message::user(conv_id, None, "Prompt"))
        .expect("insert prompt");
    let answers = ["first answer", "second answer"].map(|text| {
        let mut answer = Message::assistant(
            conv_id,
            Some(prompt_id),
            ProviderKind::OpenAi,
            "gpt-4o",
            text,
            MessageStatus::Complete,
        );
        answer.usage = Some(TokenUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            ..TokenUsage::default()
        });
        tree.insert_message(answer).expect("insert answer")
    });
    state.store.save_tree(&tree).expect("save tree");
    state.cache_tree(tree);
    (conv_id, prompt_id, answers)
}

fn register_test_stream(state: &Arc<EngineState>, conv_id: ConversationId, msg_id: MessageId) {
    let (done_tx, _done_rx) = watch::channel(false);
    state.register_conversation_stream(
        conv_id,
        msg_id,
        CancellationToken::new(),
        done_tx,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AsyncMutex::new(())),
    );
}

#[tokio::test]
async fn delete_message_repairs_the_leaf_and_refreshes_summary_and_cost() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, prompt_id, [first, second]) = seed_two_answers(&state);
    state.emit_cost_summary().await;
    while event_rx.try_recv().is_ok() {}

    handle_delete_message(&state, conv_id, second).await;

    assert_eq!(
        event_rx.try_recv().expect("deletion event"),
        CoreEvent::MessageDeleted {
            conversation_id: conv_id,
            message_id: second,
            active_leaf: Some(first),
        }
    );
    match event_rx.try_recv().expect("summary event") {
        CoreEvent::ConversationSummaryUpdated { summary } => {
            assert_eq!(summary.message_count, 2);
            assert_eq!(summary.preview.as_deref(), Some("first answer"));
        }
        other => panic!("expected sidebar summary, got {other:?}"),
    }
    match event_rx.try_recv().expect("cost event") {
        CoreEvent::CostSummaryUpdated { summary, .. } => assert_eq!(summary.total_requests, 1),
        other => panic!("expected cost summary, got {other:?}"),
    }

    let cached = state.cached_tree_clone(conv_id).expect("still cached");
    let stored = state.store.load_tree(conv_id).expect("load tree");
    for tree in [&cached, &stored] {
        assert_eq!(tree.len(), 2);
        assert!(tree.get(second).is_none());
        assert_eq!(tree.conversation().active_leaf, Some(first));
    }

    // Without a cached tree the subtree is resolved from SQLite.
    state.invalidate_cached_tree(conv_id);
    handle_delete_message(&state, conv_id, prompt_id).await;
    assert!(state.store.load_tree(conv_id).expect("load").is_empty());
}

#[tokio::test]
async fn delete_message_is_refused_only_while_its_own_subtree_streams() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, prompt_id, [first, second]) = seed_two_answers(&state);
    register_test_stream(&state, conv_id, second);

    // The streaming answer and its ancestor are both protected.
    for target in [second, prompt_id] {
        handle_delete_message(&state, conv_id, target).await;
        assert!(matches!(
            event_rx.try_recv(),
            Ok(CoreEvent::Notification {
                level: NotificationLevel::Warning,
                ..
            })
        ));
        assert_eq!(
            event_rx.try_recv().expect("the UI is told the outcome"),
            CoreEvent::MessageDeleteFailed {
                conversation_id: conv_id,
                message_id: target,
            }
        );
        assert!(event_rx.try_recv().is_err());
    }
    assert_eq!(state.store.load_tree(conv_id).expect("load").len(), 3);
    assert_eq!(state.cached_tree_clone(conv_id).expect("cached").len(), 3);

    // A sibling branch can go, and the stream keeps its cached message and the active leaf.
    handle_delete_message(&state, conv_id, first).await;
    assert_eq!(
        event_rx.try_recv().expect("deletion event"),
        CoreEvent::MessageDeleted {
            conversation_id: conv_id,
            message_id: first,
            active_leaf: Some(second),
        }
    );
    assert_eq!(state.active_stream_message_id(conv_id), Some(second));
    let cached = state.cached_tree_clone(conv_id).expect("cached");
    assert_eq!(cached.len(), 2);
    assert!(cached.get(second).is_some());
}

const SECRET_PROMPT: &str = "sk-zebra1234567890credential";

/// A conversation titled `title` with a secret prompt, its answer, and a second root prompt.
fn seed_secret_prompt(
    state: &Arc<EngineState>,
    title: &str,
) -> (ConversationId, MessageId, MessageId, MessageId) {
    let mut tree = ConversationTree::new(Conversation::new(title));
    let conv_id = tree.conversation().id;
    let other = tree
        .insert_message(Message::user(conv_id, None, "Plan a garden"))
        .expect("insert other prompt");
    let secret = tree
        .insert_message(Message::user(conv_id, None, SECRET_PROMPT))
        .expect("insert secret prompt");
    let answer = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(secret),
            ProviderKind::OpenAi,
            "gpt-4o",
            "Revoke that key.",
            MessageStatus::Complete,
        ))
        .expect("insert answer");
    state.store.save_tree(&tree).expect("save tree");
    state.cache_tree(tree);
    (conv_id, secret, answer, other)
}

fn stored_title(state: &Arc<EngineState>, conv_id: ConversationId) -> String {
    let conversation = state.store.get_conversation(conv_id).expect("stored");
    if let Some(cached) = state.cached_tree_clone(conv_id) {
        assert_eq!(cached.conversation().title, conversation.title);
    }
    conversation.title
}

#[tokio::test]
async fn deleting_the_prompt_behind_an_automatic_title_replaces_the_title() {
    let (state, mut event_rx) = test_engine_state();
    // Both ways a title is derived from a first prompt, without a recorded origin.
    for title in [
        derive_conversation_title(SECRET_PROMPT).expect("derived title"),
        shale_core::generate_auto_title(SECRET_PROMPT),
    ] {
        let (conv_id, secret, answer, other) = seed_secret_prompt(&state, &title);
        // The answer was not the source, so the title stays.
        handle_delete_message(&state, conv_id, answer).await;
        assert_eq!(stored_title(&state, conv_id), title);

        while event_rx.try_recv().is_ok() {}
        handle_delete_message(&state, conv_id, secret).await;
        assert_eq!(stored_title(&state, conv_id), "Plan a garden");
        assert!(matches!(
            event_rx.try_recv(),
            Ok(CoreEvent::MessageDeleted { .. })
        ));
        match event_rx.try_recv().expect("title event") {
            CoreEvent::ConversationUpdated { conversation } => {
                assert_eq!(conversation.title, "Plan a garden");
                assert_eq!(conversation.active_leaf, Some(other));
            }
            other => panic!("expected the new title, got {other:?}"),
        }

        // The replacement is automatic too, and an empty conversation has no title.
        handle_delete_message(&state, conv_id, other).await;
        assert_eq!(stored_title(&state, conv_id), "New Chat");
    }
}

#[tokio::test]
async fn deleting_a_message_never_changes_a_title_the_user_typed() {
    let (state, _event_rx) = test_engine_state();
    // Even one that equals the automatic title, and also after a restart, which forgets the
    // in-memory rename marker that this test never sets.
    let (conv_id, secret, ..) = seed_secret_prompt(&state, SECRET_PROMPT);
    state
        .store
        .rename_conversation(conv_id, SECRET_PROMPT)
        .expect("rename");
    handle_delete_message(&state, conv_id, secret).await;
    assert_eq!(stored_title(&state, conv_id), SECRET_PROMPT);

    // An unrecorded title that no prompt explains may have been typed in an older version.
    let (conv_id, secret, ..) = seed_secret_prompt(&state, "Credential question");
    handle_delete_message(&state, conv_id, secret).await;
    assert_eq!(stored_title(&state, conv_id), "Credential question");
}

#[tokio::test]
async fn deleting_a_source_message_replaces_a_model_written_title_and_blocks_a_late_one() {
    let (state, _event_rx) = test_engine_state();
    let (conv_id, secret, answer, _) = seed_secret_prompt(&state, "New Chat");
    persist_refined_title(&state, conv_id, "Zebra Credential".into(), answer).await;
    assert_eq!(stored_title(&state, conv_id), "Zebra Credential");

    // A fork inherits the origin, pointing at its own copy of the source.
    handle_fork_conversation(&state, conv_id, secret, None).await;
    let forked = state
        .store
        .list_conversations()
        .expect("list")
        .into_iter()
        .find(|c| c.id != conv_id)
        .expect("fork");
    assert_eq!(forked.title, "Zebra Credential (Fork)");
    let origin = state.store.conversation_title_origin(forked.id);
    let TitleOrigin::Message(copy) = origin.expect("origin") else {
        panic!("the fork lost the title origin");
    };
    handle_delete_message(&state, forked.id, copy).await;
    assert_eq!(stored_title(&state, forked.id), "New Chat");

    handle_delete_message(&state, conv_id, secret).await;
    assert_eq!(stored_title(&state, conv_id), "Plan a garden");
    // A title request that was still running when its source was deleted.
    persist_refined_title(&state, conv_id, "Zebra Credential".into(), answer).await;
    assert_eq!(stored_title(&state, conv_id), "Plan a garden");
}
