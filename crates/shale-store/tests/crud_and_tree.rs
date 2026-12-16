use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use rusqlite::Connection;
use shale_core::{
    ArenaColumn, ArenaSession, AssistantPreset, Attachment, AttachmentId, AttachmentKind,
    Conversation, ConversationId, ConversationTree, Folder, Message, MessageId, MessageStatus,
    ModelParams, PresetId, ProviderConfig, ProviderId, ProviderKind, ReasoningEffort,
    ResponseLatency, Role, TokenUsage, ToolApprovalState, ToolCallOutput, ToolCallRecord,
    builtin_presets, estimate_cost_for_model,
};
use shale_store::{MemorySecretStore, Store, StoreError};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store")
}

#[test]
fn file_store_pragmas_migrations_and_reopen_idempotency() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("nested").join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let latest = shale_store::migrations::latest_version();

    {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        assert_eq!(store.path(), Some(db_path.as_path()));
        assert_eq!(store.schema_version().unwrap(), latest);

        // Built-in presets and default provider configs seeded on first init.
        let presets = store.list_presets().unwrap();
        assert_eq!(presets.len(), builtin_presets().len());
        assert_eq!(presets[0].name, "General Assistant");

        let providers = store.list_provider_configs().unwrap();
        assert_eq!(providers.len(), ProviderKind::ALL.len());

        // Delete one preset and one provider to make sure reopening doesn't resurrect them.
        assert!(store.delete_preset(presets[0].id).unwrap());
        assert!(store.delete_provider_config(providers[0].id).unwrap());
    }

    // Inspect SQLite file pragmas / WAL mode directly via rusqlite.
    {
        let conn = Connection::open(&db_path).unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_lowercase(), "wal");
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, latest);
    }

    // Reopen: deleted built-ins stay deleted.
    {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        assert_eq!(
            store.list_presets().unwrap().len(),
            builtin_presets().len() - 1
        );
        assert_eq!(
            store.list_provider_configs().unwrap().len(),
            ProviderKind::ALL.len() - 1
        );
    }

    // Simulate a newer schema version written by a future build -> SchemaTooNew.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (999, 'future', 0)",
            [],
        )
        .unwrap();
    }
    let err = Store::open(&db_path, secrets).unwrap_err();
    assert!(matches!(
        err,
        StoreError::SchemaTooNew {
            found: 999,
            supported
        } if supported == latest
    ));
}

#[test]
fn open_colon_memory_path_works() {
    let store = Store::open(":memory:", Arc::new(MemorySecretStore::new())).unwrap();
    assert!(store.path().is_none());
    assert_eq!(
        store.schema_version().unwrap(),
        shale_store::migrations::latest_version()
    );
}

#[test]
fn conversation_tree_roundtrip_branching_and_fork_preservation() {
    let store = mem_store();
    let t0 = Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap();

    let mut conv = Conversation::new("Branching Chat");
    conv.created_at = t0;
    conv.updated_at = t0;
    let conv_id = conv.id;

    let mut tree = ConversationTree::new(conv);

    let mut u1 = Message::user(conv_id, None, "Explain Rust borrowing");
    u1.created_at = t0 + Duration::seconds(1);
    u1.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "notes.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 12,
        path: Some("/tmp/notes.png".into()),
        data_base64: Some("iVBORw0KGgo=".into()),
    });
    let u1_id = tree.insert_message(u1).unwrap();

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Borrowing lets you reference data without taking ownership.",
        MessageStatus::Complete,
    );
    a1.created_at = t0 + Duration::seconds(2);
    a1.reasoning = Some("Think clearly about shared vs mutable borrows.".into());
    a1.usage = Some(TokenUsage {
        input_tokens: 150,
        output_tokens: 80,
        reasoning_tokens: 20,
        cached_tokens: 50,
        cache_creation_tokens: 0,
    });
    a1.latency = Some(ResponseLatency::from_metrics(180, 980, 80));
    let mut tc = ToolCallRecord::pending(
        "filesystem",
        "read_file",
        serde_json::json!({"path": "lib.rs"}),
    );
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "fn main() {}".into(),
        is_error: false,
        structured_content: None,
    });
    tc.finished_at = Some(t0 + Duration::seconds(2));
    a1.tool_calls.push(tc);
    let a1_id = tree.insert_message(a1).unwrap();

    // Branch 2: edit u1 non-destructively and add a child reply.
    let u1_alt_id = tree
        .edit_and_branch(u1_id, "Explain lifetimes instead".into(), Vec::new())
        .unwrap();
    tree.get_mut(u1_alt_id).unwrap().created_at = t0 + Duration::seconds(3);

    let mut a2 = Message::assistant(
        conv_id,
        Some(u1_alt_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "Lifetimes describe how long references remain valid.",
        MessageStatus::Complete,
    );
    a2.created_at = t0 + Duration::seconds(4);
    let a2_id = tree.insert_message(a2).unwrap();

    // Regenerate assistant under u1_alt (2nd assistant sibling).
    let mut a2_regen = Message::assistant(
        conv_id,
        Some(u1_alt_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "Lifetimes are compile-time regions proving references never dangle.",
        MessageStatus::Complete,
    );
    a2_regen.created_at = t0 + Duration::seconds(5);
    let a2_regen_id = tree.insert_message(a2_regen).unwrap();

    // Save entire tree and reload.
    store.save_tree(&tree).unwrap();
    let mut loaded = store.load_tree(conv_id).unwrap();

    assert_eq!(loaded.len(), 5);
    assert_eq!(loaded.conversation().active_leaf, Some(a2_regen_id));
    assert_eq!(loaded.siblings(u1_alt_id), (1, 2, vec![u1_id, u1_alt_id]));
    assert_eq!(
        loaded.siblings(a2_regen_id),
        (1, 2, vec![a2_id, a2_regen_id])
    );

    let loaded_a1 = loaded.get(a1_id).unwrap();
    assert_eq!(
        loaded_a1.reasoning.as_deref(),
        Some("Think clearly about shared vs mutable borrows.")
    );
    assert_eq!(loaded_a1.provider_id, Some(ProviderKind::Anthropic));
    assert_eq!(
        loaded_a1.model_id.as_deref(),
        Some("claude-sonnet-4-20250514")
    );
    assert_eq!(loaded_a1.usage.unwrap().cached_tokens, 50);
    assert_eq!(loaded_a1.tool_calls.len(), 1);
    assert_eq!(loaded_a1.tool_calls[0].tool_name, "read_file");

    let loaded_u1 = loaded.get(u1_id).unwrap();
    assert_eq!(loaded_u1.attachments.len(), 1);
    assert_eq!(
        loaded_u1.attachments[0].data_base64.as_deref(),
        Some("iVBORw0KGgo=")
    );

    // Fork from a1 and persist the forked tree cleanly.
    let fork = loaded.fork_from(a1_id, "Forked Chat").unwrap();
    let fork_id = fork.conversation().id;
    store.save_tree(&fork).unwrap();
    let reloaded_fork = store.load_tree(fork_id).unwrap();
    assert_eq!(reloaded_fork.len(), 2);
    assert_eq!(reloaded_fork.conversation().title, "Forked Chat");

    // Switch sibling in memory and persist new active leaf.
    let switched = loaded.switch_sibling(u1_alt_id, -1).unwrap();
    assert_eq!(switched, a1_id);
    store.set_active_leaf(conv_id, Some(switched)).unwrap();
    assert_eq!(
        store.load_tree(conv_id).unwrap().conversation().active_leaf,
        Some(a1_id)
    );

    // Deleting the branching conversation cascades cleanly with FK ON.
    assert!(store.delete_conversation(conv_id).unwrap());
    assert!(!store.delete_conversation(conv_id).unwrap());
    assert!(matches!(
        store.load_tree(conv_id),
        Err(StoreError::NotFound {
            entity: "conversation",
            ..
        })
    ));
    // Forked conversation remains intact.
    assert_eq!(store.load_tree(fork_id).unwrap().len(), 2);
}

#[test]
fn conversation_listing_pinning_folders_and_message_updates() {
    let store = mem_store();
    let t0 = Utc.with_ymd_and_hms(2026, 5, 2, 10, 0, 0).unwrap();

    let work = Folder::new("Work", 1);
    let personal = Folder::new("Personal", 2);
    store.create_folder(&work).unwrap();
    store.create_folder(&personal).unwrap();
    assert_eq!(store.list_folders().unwrap().len(), 2);
    store.rename_folder(work.id, "Engineering").unwrap();
    store.set_folder_order(personal.id, 0).unwrap();
    let folders = store.list_folders().unwrap();
    assert_eq!(folders[0].name, "Personal");
    assert_eq!(folders[1].name, "Engineering");

    let mut c1 = Conversation::new("Older");
    c1.created_at = t0;
    c1.updated_at = t0;
    let mut c2 = Conversation::new("Newer");
    c2.created_at = t0 + Duration::seconds(10);
    c2.updated_at = t0 + Duration::seconds(10);
    let mut c3 = Conversation::new("Pinned");
    c3.created_at = t0 - Duration::seconds(100);
    c3.updated_at = t0 - Duration::seconds(100);
    c3.pinned = true;

    store.create_conversation(&c1).unwrap();
    store.create_conversation(&c2).unwrap();
    store.create_conversation(&c3).unwrap();

    store
        .move_conversation_to_folder(c1.id, Some(work.id))
        .unwrap();
    store.rename_conversation(c2.id, "Newer Renamed").unwrap();
    store.set_conversation_pinned(c1.id, true).unwrap();

    let listed = store.list_conversations().unwrap();
    let ids: Vec<ConversationId> = listed.iter().map(|s| s.id).collect();
    // Pinned first (c1 has newer updated_at than c3), then unpinned (c2).
    assert_eq!(ids, vec![c1.id, c3.id, c2.id]);
    assert_eq!(listed[2].title, "Newer Renamed");

    // Folder filtering
    assert_eq!(
        store
            .list_conversations_in_folder(Some(work.id))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store.list_conversations_in_folder(None).unwrap().len(), 2);

    // Deleting folder unfiles its conversations (ON DELETE SET NULL).
    assert!(store.delete_folder(work.id).unwrap());
    assert_eq!(store.get_conversation(c1.id).unwrap().folder_id, None);

    // Insert & mutate messages
    let mut msg = Message::assistant(
        c2.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "initial",
        MessageStatus::Streaming,
    );
    msg.created_at = t0 + Duration::seconds(20);
    store.insert_message(&msg).unwrap();

    store
        .update_message_content(msg.id, "updated text", Some("step 1"))
        .unwrap();
    store
        .update_message_usage(
            msg.id,
            Some(&TokenUsage {
                input_tokens: 10,
                output_tokens: 20,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_creation_tokens: 0,
            }),
        )
        .unwrap();
    store
        .update_message_latency(msg.id, Some(&ResponseLatency::from_metrics(50, 500, 20)))
        .unwrap();
    let tc = ToolCallRecord::pending("srv", "tool", serde_json::json!({}));
    store.update_message_tool_calls(msg.id, &[tc]).unwrap();

    // Recover interrupted streaming messages -> marks as Cancelled.
    assert_eq!(store.recover_interrupted_messages().unwrap(), 1);
    let reloaded = store.get_message(msg.id).unwrap();
    assert_eq!(reloaded.content, "updated text");
    assert_eq!(reloaded.reasoning.as_deref(), Some("step 1"));
    assert_eq!(reloaded.status, MessageStatus::Cancelled);
    assert_eq!(reloaded.tool_calls.len(), 1);
    assert_eq!(store.count_messages().unwrap(), 1);

    // Update status to Complete.
    store
        .update_message_status(msg.id, &MessageStatus::Complete)
        .unwrap();
    assert_eq!(store.recover_interrupted_messages().unwrap(), 0);
}

#[test]
fn recover_interrupted_messages_up_to_respects_seq_cutoff() {
    let store = mem_store();
    assert_eq!(store.max_message_seq().unwrap(), 0);
    assert_eq!(store.recover_interrupted_messages_up_to(0).unwrap(), 0);

    let conv_a = Conversation::new("Orphaned Thread");
    let conv_b = Conversation::new("Live Thread");
    store.create_conversation(&conv_a).unwrap();
    store.create_conversation(&conv_b).unwrap();

    let orphaned_streaming = Message::assistant(
        conv_a.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "partial before crash",
        MessageStatus::Streaming,
    );
    let orphaned_pending = Message::assistant(
        conv_a.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "",
        MessageStatus::Pending,
    );
    store.insert_message(&orphaned_streaming).unwrap();
    store.insert_message(&orphaned_pending).unwrap();

    // Capture startup cutoff before any post-startup live turn is inserted.
    let cutoff = store.max_message_seq().unwrap();
    assert!(cutoff >= 2);

    // Simulate an early live turn inserted after startup.
    let live_streaming = Message::assistant(
        conv_b.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "live chunk",
        MessageStatus::Streaming,
    );
    store.insert_message(&live_streaming).unwrap();
    assert!(store.max_message_seq().unwrap() > cutoff);

    // Recovery bounded to `cutoff` repairs both pre-startup rows without touching the live turn.
    assert_eq!(store.recover_interrupted_messages_up_to(cutoff).unwrap(), 2);
    assert_eq!(
        store.get_message(orphaned_streaming.id).unwrap().status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(orphaned_pending.id).unwrap().status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(live_streaming.id).unwrap().status,
        MessageStatus::Streaming
    );
}

#[test]
fn presets_providers_arena_and_settings_crud() {
    let store = mem_store();

    // Custom preset upsert + get + delete
    let mut preset = AssistantPreset {
        id: PresetId::new(),
        name: "SQL Expert".into(),
        description: "SQLite wizard".into(),
        icon: "database".into(),
        system_prompt: "Optimize SQL queries.".into(),
        default_provider: Some(ProviderKind::OpenAi),
        default_model: Some("gpt-4.1".into()),
        default_params: ModelParams {
            temperature: Some(0.1),
            reasoning_effort: Some(ReasoningEffort::High),
            ..ModelParams::default()
        },
        enabled_mcp_servers: vec!["sqlite".into()],
        hotkey_slot: Some(9),
    };
    store.upsert_preset(&preset).unwrap();
    assert_eq!(store.get_preset(preset.id).unwrap(), preset);
    preset.name = "SQLite Tuning Expert".into();
    store.upsert_preset(&preset).unwrap();
    assert_eq!(
        store.get_preset(preset.id).unwrap().name,
        "SQLite Tuning Expert"
    );
    assert!(store.delete_preset(preset.id).unwrap());

    // Custom OpenAI-compatible provider config
    let cfg = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Together".into(),
        base_url: "https://api.together.xyz/v1".into(),
        enabled: true,
        keychain_account: "together-api-key".into(),
    };
    store.upsert_provider_config(&cfg).unwrap();
    assert!(
        store
            .list_provider_configs()
            .unwrap()
            .iter()
            .any(|p| p.id == cfg.id)
    );
    assert!(store.delete_provider_config(cfg.id).unwrap());

    // Arena session CRUD
    let cols = vec![
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
    ];
    let mut session = ArenaSession::new("Compare quicksort vs mergesort", cols).unwrap();
    session.created_at = Utc.with_ymd_and_hms(2026, 5, 3, 14, 30, 0).unwrap();
    session
        .append_delta(0, "Quicksort is in-place", None)
        .unwrap();
    session
        .append_delta(1, "Mergesort is stable", Some("Thinking"))
        .unwrap();
    session.pick_winner(1).unwrap();
    store.save_arena_session(&session).unwrap();
    let loaded = store.load_arena_session(session.id).unwrap();
    assert_eq!(loaded, session);
    assert_eq!(store.list_arena_sessions(10).unwrap().len(), 1);
    assert!(store.delete_arena_session(session.id).unwrap());
    assert!(store.list_arena_sessions(10).unwrap().is_empty());

    // Settings
    store.set_setting("theme", "shale-dark").unwrap();
    assert_eq!(
        store.get_setting("theme").unwrap().as_deref(),
        Some("shale-dark")
    );
    store
        .set_setting_json("window_size", &(1440u32, 900u32))
        .unwrap();
    assert_eq!(
        store.get_setting_json::<(u32, u32)>("window_size").unwrap(),
        Some((1440, 900))
    );
    assert!(store.delete_setting("theme").unwrap());
    assert_eq!(store.get_setting("theme").unwrap(), None);
}

#[test]
fn compute_cost_summary_aggregates_per_model_and_handles_local_and_cached() {
    let store = mem_store();
    let conv = Conversation::new("Cost Tracking");
    store.create_conversation(&conv).unwrap();

    let u_gpt = TokenUsage {
        input_tokens: 100_000,
        output_tokens: 50_000,
        reasoning_tokens: 0,
        cached_tokens: 20_000,
        cache_creation_tokens: 0,
    };
    let u_claude = TokenUsage {
        input_tokens: 200_000,
        output_tokens: 100_000,
        reasoning_tokens: 10_000,
        cached_tokens: 50_000,
        cache_creation_tokens: 0,
    };
    let u_local = TokenUsage {
        input_tokens: 500_000,
        output_tokens: 100_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    };

    let mut msgs = Vec::new();
    for i in 0..2 {
        let mut m = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            format!("gpt reply {i}"),
            MessageStatus::Complete,
        );
        m.usage = Some(u_gpt);
        msgs.push(m);
    }
    let mut claude = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-20250514",
        "opus reply",
        MessageStatus::Complete,
    );
    claude.usage = Some(u_claude);
    msgs.push(claude);

    let mut local = Message::assistant(
        conv.id,
        None,
        ProviderKind::Ollama,
        "qwen2.5-coder:14b",
        "local reply",
        MessageStatus::Complete,
    );
    local.usage = Some(u_local);
    msgs.push(local);

    // User message without usage should be ignored.
    msgs.push(Message {
        id: MessageId::new(),
        conversation_id: conv.id,
        parent_id: None,
        role: Role::User,
        content: "hi".into(),
        reasoning: None,
        model_id: None,
        provider_id: None,
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        usage: None,
        latency: None,
        created_at: Utc::now(),
        status: MessageStatus::Complete,
    });

    store.insert_messages(&msgs).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 4);
    assert_eq!(summary.by_model.len(), 3);
    // Highest-spend model first (claude-opus-4)
    assert_eq!(summary.by_model[0].model_id, "claude-opus-4-20250514");
    assert_eq!(summary.by_model[1].model_id, "gpt-4.1");
    assert_eq!(summary.by_model[1].request_count, 2);
    assert_eq!(summary.by_model[1].usage.input_tokens, 200_000);
    assert_eq!(summary.by_model[1].usage.cached_tokens, 40_000);

    // Local Ollama model has 0.0 USD cost.
    let ollama_row = summary
        .by_model
        .iter()
        .find(|b| b.provider_kind == ProviderKind::Ollama)
        .unwrap();
    assert!((ollama_row.cost_usd - 0.0).abs() < 1e-12);
    assert_eq!(ollama_row.usage.input_tokens, 500_000);

    let expected_gpt =
        estimate_cost_for_model(ProviderKind::OpenAi, "gpt-4.1", &u_gpt).unwrap() * 2.0;
    let expected_claude =
        estimate_cost_for_model(ProviderKind::Anthropic, "claude-opus-4-20250514", &u_claude)
            .unwrap();
    assert!((summary.total_cost_usd - (expected_gpt + expected_claude)).abs() < 1e-9);
}

#[test]
fn fork_from_does_not_double_count_usage_or_cost() {
    let store = mem_store();
    let conv = Conversation::new("Cost Dedup Original");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Summarize this book"))
        .unwrap();
    let mut a1 = Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Here is the summary.",
        MessageStatus::Complete,
    );
    a1.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    a1.latency = Some(ResponseLatency::from_metrics(120, 1_500, 90));
    let a1_id = tree.insert_message(a1).unwrap();
    store.save_tree(&tree).unwrap();

    let baseline = store.compute_cost_summary().unwrap();
    assert_eq!(baseline.total_requests, 1);
    assert_eq!(baseline.total_usage.input_tokens, 1_000_000);
    assert!((baseline.total_cost_usd - 2.5).abs() < 1e-9);

    // Fork once and persist via save_tree: cost and token counts must NOT double.
    let fork1 = tree.fork_from(a1_id, "Fork 1").unwrap();
    let fork1_id = fork1.conversation().id;
    let fork1_leaf = fork1.conversation().active_leaf.unwrap();
    store.save_tree(&fork1).unwrap();

    let after_fork1 = store.compute_cost_summary().unwrap();
    assert_eq!(after_fork1.total_requests, 1);
    assert_eq!(after_fork1.total_usage.input_tokens, 1_000_000);
    assert!((after_fork1.total_cost_usd - 2.5).abs() < 1e-9);

    // Reloaded forked messages have cleared usage and latency in SQLite.
    let reloaded_fork1 = store.load_tree(fork1_id).unwrap();
    for msg in reloaded_fork1.all_messages() {
        assert_eq!(msg.usage, None);
        assert_eq!(msg.latency, None);
    }

    // Fork a second time (including from the fork itself): still no inflation.
    let fork2 = reloaded_fork1.fork_from(fork1_leaf, "Fork 2").unwrap();
    store.save_tree(&fork2).unwrap();
    let after_fork2 = store.compute_cost_summary().unwrap();
    assert_eq!(after_fork2.total_requests, 1);
    assert_eq!(after_fork2.total_usage.input_tokens, 1_000_000);
    assert!((after_fork2.total_cost_usd - 2.5).abs() < 1e-9);

    // Adding a brand-new reply on the forked conversation counts ONLY the new reply.
    let u2 = Message::user(fork1_id, Some(fork1_leaf), "Follow-up on fork");
    let u2_id = u2.id;
    store.insert_message(&u2).unwrap();
    let mut a2 = Message::assistant(
        fork1_id,
        Some(u2_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "New forked answer.",
        MessageStatus::Complete,
    );
    a2.usage = Some(TokenUsage {
        input_tokens: 500_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    store.insert_message(&a2).unwrap();

    let after_new_turn = store.compute_cost_summary().unwrap();
    assert_eq!(after_new_turn.total_requests, 2);
    assert_eq!(after_new_turn.total_usage.input_tokens, 1_500_000);
    assert!((after_new_turn.total_cost_usd - 3.75).abs() < 1e-9);
}

#[test]
fn compute_cost_summary_tracks_cache_writes_legacy_json_and_unpriced_requests() {
    let store = mem_store();
    let conv = Conversation::new("Issue 129 Cost Tracking");
    store.create_conversation(&conv).unwrap();

    // 1. Opus 4.7 with cache writes: 100k uncached ($0.50) + 200k cache-read ($0.10)
    //    + 400k cache-write ($2.50 @ 1.25x = $6.25/M) + 20k output ($0.50) = $3.60.
    let mut opus47 = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-7",
        "opus 4.7 reply",
        MessageStatus::Complete,
    );
    opus47.usage = Some(TokenUsage {
        input_tokens: 700_000,
        output_tokens: 20_000,
        reasoning_tokens: 0,
        cached_tokens: 200_000,
        cache_creation_tokens: 400_000,
    });
    store.insert_message(&opus47).unwrap();

    // 2. Unpriced cloud model: must increment unpriced_requests instead of counting as $0.
    let mut unpriced = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-experimental-unpriced",
        "unpriced reply",
        MessageStatus::Complete,
    );
    unpriced.usage = Some(TokenUsage {
        input_tokens: 50_000,
        output_tokens: 10_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    store.insert_message(&unpriced).unwrap();

    // 3. Local model: genuinely free ($0.00), NOT unpriced.
    let mut local = Message::assistant(
        conv.id,
        None,
        ProviderKind::Ollama,
        "my-custom-local-gguf",
        "local reply",
        MessageStatus::Complete,
    );
    local.usage = Some(TokenUsage {
        input_tokens: 10_000,
        output_tokens: 5_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    store.insert_message(&local).unwrap();

    // 4. Legacy SQLite JSON without `cache_creation_tokens` still deserializes cleanly.
    let mut legacy = Message::assistant(
        conv.id,
        None,
        ProviderKind::Google,
        "gemini-3-flash-preview",
        "gemini 3 flash reply",
        MessageStatus::Complete,
    );
    let legacy_usage: TokenUsage = serde_json::from_str(
        r#"{"input_tokens":1000000,"output_tokens":0,"reasoning_tokens":0,"cached_tokens":0}"#,
    )
    .unwrap();
    assert_eq!(legacy_usage.cache_creation_tokens, 0);
    legacy.usage = Some(legacy_usage);
    store.insert_message(&legacy).unwrap();

    // 5. Hosted open-weight models on cloud providers (OpenRouter / Groq / Cerebras)
    //    must NOT silently bill $0 as free local models; they count as unpriced_requests.
    let mut or_llama = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "meta-llama/llama-3.3-70b-instruct",
        "openrouter llama reply",
        MessageStatus::Complete,
    );
    or_llama.usage = Some(TokenUsage {
        input_tokens: 25_000,
        output_tokens: 5_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    store.insert_message(&or_llama).unwrap();

    let mut groq_llama = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAiCompatible,
        "llama-3.3-70b-versatile",
        "groq llama reply",
        MessageStatus::Complete,
    );
    groq_llama.usage = Some(TokenUsage {
        input_tokens: 30_000,
        output_tokens: 4_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    store.insert_message(&groq_llama).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 6);
    assert_eq!(summary.unpriced_requests, 3);
    assert_eq!(summary.total_usage.cache_creation_tokens, 400_000);
    // $3.60 (opus 4.7) + $0.50 (gemini-3-flash-preview) = $4.10
    assert!(
        (summary.total_cost_usd - 4.10).abs() < 1e-9,
        "expected $4.10, got {}",
        summary.total_cost_usd
    );

    for unpriced_model in [
        "claude-experimental-unpriced",
        "meta-llama/llama-3.3-70b-instruct",
        "llama-3.3-70b-versatile",
    ] {
        let row = summary
            .by_model
            .iter()
            .find(|r| r.model_id == unpriced_model)
            .unwrap_or_else(|| panic!("missing row for {unpriced_model}"));
        assert_eq!(row.unpriced_requests, 1, "model {unpriced_model}");
        assert!((row.cost_usd - 0.0).abs() < 1e-9, "model {unpriced_model}");
    }

    let local_row = summary
        .by_model
        .iter()
        .find(|r| r.model_id == "my-custom-local-gguf")
        .expect("local row");
    assert_eq!(local_row.unpriced_requests, 0);
    assert!((local_row.cost_usd - 0.0).abs() < 1e-9);
}

#[test]
fn compute_cost_summary_includes_arena_columns_and_merges_with_messages() {
    let store = mem_store();
    let conv = Conversation::new("Chat + Arena");
    store.create_conversation(&conv).unwrap();

    // 1. Baseline chat message on gpt-4o: 1M input => $2.50.
    let mut chat_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "chat reply",
        MessageStatus::Complete,
    );
    chat_msg.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    store.insert_message(&chat_msg).unwrap();

    // 2. Arena session with 4 columns:
    //    - col 0: gpt-4o (cost_usd: None -> falls back to estimate_cost_for_model = $2.25)
    //    - col 1: claude-sonnet-4-6 (explicit cost_usd: Some(1.35))
    //    - col 2: unpriced OpenRouter model (cost_usd: None -> unpriced_requests += 1)
    //    - col 3: failed column with usage: None (ignored)
    let mut col0 = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
    col0.content = "arena gpt-4o reply".into();
    col0.status = MessageStatus::Complete;
    col0.usage = Some(TokenUsage {
        input_tokens: 500_000,
        output_tokens: 100_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });

    let mut col1 = ArenaColumn::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        ModelParams::default(),
    );
    col1.content = "arena claude reply".into();
    col1.status = MessageStatus::Complete;
    col1.usage = Some(TokenUsage {
        input_tokens: 200_000,
        output_tokens: 50_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    col1.cost_usd = Some(1.35);

    let mut col2 = ArenaColumn::new(
        ProviderKind::OpenRouter,
        "vendor/unpriced-arena-model",
        ModelParams::default(),
    );
    col2.content = "arena unpriced reply".into();
    col2.status = MessageStatus::Complete;
    col2.usage = Some(TokenUsage {
        input_tokens: 10_000,
        output_tokens: 2_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });

    let mut col3 = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o-mini", ModelParams::default());
    col3.status = MessageStatus::Error("timeout".into());

    let mut session =
        ArenaSession::new("Compare models", vec![col0, col1, col2, col3]).expect("valid session");
    store.save_arena_session(&session).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    // 1 chat message + 3 arena columns with usage = 4 requests (failed col3 ignored).
    assert_eq!(summary.total_requests, 4);
    assert_eq!(summary.unpriced_requests, 1);
    assert_eq!(summary.total_usage.input_tokens, 1_710_000);
    assert_eq!(summary.total_usage.output_tokens, 152_000);
    // $2.50 (chat gpt-4o) + $2.25 (arena gpt-4o) + $1.35 (arena claude) = $6.10.
    assert!(
        (summary.total_cost_usd - 6.10).abs() < 1e-9,
        "expected $6.10, got {}",
        summary.total_cost_usd
    );

    let gpt_row = summary
        .by_model
        .iter()
        .find(|r| r.provider_kind == ProviderKind::OpenAi && r.model_id == "gpt-4o")
        .expect("merged gpt-4o row");
    assert_eq!(gpt_row.request_count, 2);
    assert_eq!(gpt_row.usage.input_tokens, 1_500_000);
    assert_eq!(gpt_row.usage.output_tokens, 100_000);
    assert!((gpt_row.cost_usd - 4.75).abs() < 1e-9);

    let unpriced_row = summary
        .by_model
        .iter()
        .find(|r| r.model_id == "vendor/unpriced-arena-model")
        .expect("unpriced arena row");
    assert_eq!(unpriced_row.request_count, 1);
    assert_eq!(unpriced_row.unpriced_requests, 1);
    assert!((unpriced_row.cost_usd - 0.0).abs() < 1e-9);

    // 3. Picking winner and promoting into a chat with usage=None must not double-count.
    session.pick_winner(0).unwrap();
    store.save_arena_session(&session).unwrap();
    let promoted = Conversation::new("Promoted Arena Winner");
    store.create_conversation(&promoted).unwrap();
    let promoted_msg = Message::assistant(
        promoted.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "arena gpt-4o reply",
        MessageStatus::Complete,
    );
    store.insert_message(&promoted_msg).unwrap();

    let after_promote = store.compute_cost_summary().unwrap();
    assert_eq!(after_promote.total_requests, 4);
    assert!((after_promote.total_cost_usd - 6.10).abs() < 1e-9);

    // 4. Deleting the arena session removes its spend while keeping the chat message.
    assert!(store.delete_arena_session(session.id).unwrap());
    let after_delete = store.compute_cost_summary().unwrap();
    assert_eq!(after_delete.total_requests, 1);
    assert!((after_delete.total_cost_usd - 2.50).abs() < 1e-9);
}

#[test]
fn compute_cost_summary_filters_by_7d_30d_and_all_time_periods() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open_in_memory(secrets).unwrap();
    let now = chrono::Utc::now();

    let conv = Conversation::new("Issue 115 Period Filtering");
    store.create_conversation(&conv).unwrap();

    let make_msg = |days_ago: i64, input_tokens: u64, output_tokens: u64| {
        let mut msg = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-5.4",
            format!("reply {days_ago}d ago"),
            MessageStatus::Complete,
        );
        msg.created_at = now - chrono::Duration::days(days_ago);
        msg.usage = Some(TokenUsage {
            input_tokens,
            output_tokens,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        });
        msg
    };

    // Seed messages at 2 days, 15 days, and 60 days ago with distinct token counts.
    let m_2d = make_msg(2, 1_000_000, 0);
    let m_15d = make_msg(15, 2_000_000, 0);
    let m_60d = make_msg(60, 4_000_000, 0);

    let cost_2d = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        m_2d.usage.as_ref().unwrap(),
    )
    .expect("gpt-5.4 priced");
    let cost_15d = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        m_15d.usage.as_ref().unwrap(),
    )
    .expect("gpt-5.4 priced");
    let cost_60d = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        m_60d.usage.as_ref().unwrap(),
    )
    .expect("gpt-5.4 priced");

    store.insert_message(&m_2d).unwrap();
    store.insert_message(&m_15d).unwrap();
    store.insert_message(&m_60d).unwrap();

    let summary_7d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last7Days, now)
        .unwrap();
    assert_eq!(summary_7d.total_requests, 1);
    assert_eq!(summary_7d.total_usage.input_tokens, 1_000_000);
    assert!((summary_7d.total_cost_usd - cost_2d).abs() < 1e-9);

    let summary_30d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last30Days, now)
        .unwrap();
    assert_eq!(summary_30d.total_requests, 2);
    assert_eq!(summary_30d.total_usage.input_tokens, 3_000_000);
    assert!((summary_30d.total_cost_usd - (cost_2d + cost_15d)).abs() < 1e-9);

    let summary_all = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::AllTime, now)
        .unwrap();
    assert_eq!(summary_all.total_requests, 3);
    assert_eq!(summary_all.total_usage.input_tokens, 7_000_000);
    assert!((summary_all.total_cost_usd - (cost_2d + cost_15d + cost_60d)).abs() < 1e-9);

    // Unfiltered convenience method matches AllTime.
    assert_eq!(store.compute_cost_summary().unwrap(), summary_all);

    // Arena sessions must also respect the period cutoff so old Arena spend does not leak.
    let make_arena = |days_ago: i64, cost_usd: f64| {
        let mut col = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        col.content = format!("arena {days_ago}d ago");
        col.status = MessageStatus::Complete;
        col.usage = Some(TokenUsage {
            input_tokens: 100_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        });
        col.cost_usd = Some(cost_usd);
        let mut session = ArenaSession::new("Arena period test", vec![col]).unwrap();
        session.created_at = now - chrono::Duration::days(days_ago);
        session
    };
    store.save_arena_session(&make_arena(3, 1.0)).unwrap();
    store.save_arena_session(&make_arena(20, 2.0)).unwrap();
    store.save_arena_session(&make_arena(60, 4.0)).unwrap();

    let with_arena_7d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last7Days, now)
        .unwrap();
    assert_eq!(with_arena_7d.total_requests, 2);
    assert!((with_arena_7d.total_cost_usd - (cost_2d + 1.0)).abs() < 1e-9);

    let with_arena_30d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last30Days, now)
        .unwrap();
    assert_eq!(with_arena_30d.total_requests, 4);
    assert!((with_arena_30d.total_cost_usd - (cost_2d + cost_15d + 3.0)).abs() < 1e-9);

    let with_arena_all = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::AllTime, now)
        .unwrap();
    assert_eq!(with_arena_all.total_requests, 6);
    assert!((with_arena_all.total_cost_usd - (cost_2d + cost_15d + cost_60d + 7.0)).abs() < 1e-9);
}

#[test]
fn load_tree_call_count_and_fast_path_message_decoding() {
    let store = mem_store();
    assert_eq!(store.load_tree_call_count(), 0);

    let conv = Conversation::new("Fast-Path Decode Check");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let sys = Message {
        id: MessageId::new(),
        conversation_id: conv_id,
        parent_id: None,
        role: Role::System,
        content: "System prompt".into(),
        reasoning: None,
        model_id: None,
        provider_id: None,
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        usage: None,
        latency: None,
        created_at: chrono::Utc::now(),
        status: MessageStatus::Complete,
    };
    let sys_id = tree.insert_message(sys).unwrap();

    let mut usr = Message::user(conv_id, Some(sys_id), "Hello with attachment");
    usr.attachments.push(shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "note.txt".into(),
        mime_type: "text/plain".into(),
        kind: shale_core::AttachmentKind::TextSnippet,
        size_bytes: 5,
        path: None,
        data_base64: Some("aGVsbG8=".into()),
    });
    let usr_id = tree.insert_message(usr).unwrap();

    let mut asst_streaming = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "partial",
        MessageStatus::Streaming,
    );
    asst_streaming
        .tool_calls
        .push(shale_core::ToolCallRecord::pending(
            "local",
            "search",
            serde_json::json!({"q": "rust"}),
        ));
    let _asst_streaming_id = tree.insert_message(asst_streaming).unwrap();

    let asst_pending = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-5",
        "",
        MessageStatus::Pending,
    );
    let _asst_pending_id = tree.insert_message(asst_pending).unwrap();

    let asst_cancelled = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::Google,
        "gemini-2.5-pro",
        "stopped",
        MessageStatus::Cancelled,
    );
    let _asst_cancelled_id = tree.insert_message(asst_cancelled).unwrap();

    let asst_error = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "",
        MessageStatus::Error("upstream timeout".into()),
    );
    let asst_error_id = tree.insert_message(asst_error).unwrap();

    let tool_msg = Message {
        id: MessageId::new(),
        conversation_id: conv_id,
        parent_id: Some(asst_error_id),
        role: Role::Tool,
        content: "tool output".into(),
        reasoning: None,
        model_id: None,
        provider_id: None,
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        usage: None,
        latency: None,
        created_at: chrono::Utc::now(),
        status: MessageStatus::Complete,
    };
    let tool_id = tree.insert_message(tool_msg).unwrap();

    store.save_tree(&tree).unwrap();
    assert_eq!(store.load_tree_call_count(), 0);

    let loaded = store.load_tree(conv_id).unwrap();
    assert_eq!(store.load_tree_call_count(), 1);
    assert_eq!(loaded.len(), 7);
    assert_eq!(loaded.get(sys_id).unwrap().role, Role::System);
    assert_eq!(loaded.get(usr_id).unwrap().attachments.len(), 1);
    assert_eq!(
        loaded.get(asst_error_id).unwrap().status,
        MessageStatus::Error("upstream timeout".into())
    );
    assert_eq!(loaded.get(tool_id).unwrap().role, Role::Tool);

    let _ = store.load_tree(conv_id).unwrap();
    assert_eq!(store.load_tree_call_count(), 2);
}
