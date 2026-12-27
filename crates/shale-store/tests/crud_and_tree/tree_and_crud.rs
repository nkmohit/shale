use super::*;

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
        blob_sha256: None,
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
        provider_cost_usd: None,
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
        parts: Vec::new(),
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
    assert!(loaded_u1.attachments[0].data_base64.is_none());
    let expected_sha = loaded_u1.attachments[0].blob_sha256.clone();
    assert!(expected_sha.is_some());
    assert_eq!(
        store.get_message(u1_id).unwrap().attachments[0]
            .data_base64
            .as_deref(),
        Some("iVBORw0KGgo=")
    );

    // Fork from a1 using the lazy tree and persist the forked tree cleanly.
    let fork = loaded.fork_from(a1_id, "Forked Chat").unwrap();
    let fork_id = fork.conversation().id;
    store.save_tree(&fork).unwrap();
    let mut reloaded_fork = store.load_tree(fork_id).unwrap();
    assert_eq!(reloaded_fork.len(), 2);
    assert_eq!(reloaded_fork.conversation().title, "Forked Chat");
    let fork_u1 = reloaded_fork.current_active_path()[0].id;
    assert_eq!(
        reloaded_fork.get(fork_u1).unwrap().attachments[0].blob_sha256,
        expected_sha
    );
    store.hydrate_tree(&mut reloaded_fork).unwrap();
    assert_eq!(
        reloaded_fork.get(fork_u1).unwrap().attachments[0]
            .data_base64
            .as_deref(),
        Some("iVBORw0KGgo=")
    );

    // Switch sibling in memory and persist new active leaf.
    let switched = loaded.switch_sibling(u1_alt_id, -1).unwrap();
    assert_eq!(switched, a1_id);
    store.set_active_leaf(conv_id, Some(switched)).unwrap();
    assert_eq!(
        store.load_tree(conv_id).unwrap().conversation().active_leaf,
        Some(a1_id)
    );

    // The SQL branch count agrees with the in-memory tree, and unknown conversations have none.
    let expected_branches = store.load_tree(conv_id).unwrap().branch_count();
    assert!(expected_branches > 1);
    assert_eq!(
        store.count_conversation_branches(conv_id).unwrap(),
        expected_branches
    );
    assert_eq!(store.count_conversation_branches(fork_id).unwrap(), 1);
    assert_eq!(
        store
            .count_conversation_branches(ConversationId::new())
            .unwrap(),
        0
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
                provider_cost_usd: None,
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
    assert_eq!(
        reloaded.tool_calls[0].approval,
        ToolApprovalState::Denied {
            reason: "interrupted".into(),
        }
    );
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
fn recover_interrupted_messages_rewrites_unfinished_tool_calls_611() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("recovery_611.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("Crash recovery 611");
    store.create_conversation(&conv).unwrap();

    // Streaming message with mixed tool-call states:
    // Pending, Approved (no output), Approved (with output), Denied, Cancelled.
    let mut streaming_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "partial",
        MessageStatus::Streaming,
    );
    let tc_pending = ToolCallRecord::pending("fs", "write", serde_json::json!({"p": "a"}));
    let mut tc_running = ToolCallRecord::pending("fs", "read", serde_json::json!({"p": "b"}));
    tc_running.approval = ToolApprovalState::Approved;
    let mut tc_finished = ToolCallRecord::pending("fs", "stat", serde_json::json!({"p": "c"}));
    tc_finished.approval = ToolApprovalState::Approved;
    tc_finished.output = Some(ToolCallOutput {
        content: "ok".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    let mut tc_denied = ToolCallRecord::pending("fs", "rm", serde_json::json!({"p": "d"}));
    tc_denied.approval = ToolApprovalState::Denied {
        reason: "Denied by user".into(),
    };
    let mut tc_cancelled = ToolCallRecord::pending("fs", "mv", serde_json::json!({"p": "e"}));
    tc_cancelled.approval = ToolApprovalState::Cancelled {
        reason: "user cancelled".into(),
    };
    streaming_msg.tool_calls = vec![
        tc_pending,
        tc_running,
        tc_finished.clone(),
        tc_denied.clone(),
        tc_cancelled.clone(),
    ];
    store.insert_message(&streaming_msg).unwrap();

    // Pending message with a Pending tool call.
    let mut pending_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "",
        MessageStatus::Pending,
    );
    let tc_on_pending = ToolCallRecord::pending("shell", "ls", serde_json::json!({}));
    pending_msg.tool_calls = vec![tc_on_pending];
    store.insert_message(&pending_msg).unwrap();

    // Non-in-progress messages (Complete, Error, Cancelled) must not be modified by recovery.
    let mut complete_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "done",
        MessageStatus::Complete,
    );
    complete_msg.tool_calls = vec![ToolCallRecord::pending("fs", "noop", serde_json::json!({}))];
    store.insert_message(&complete_msg).unwrap();

    let mut error_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "failed",
        MessageStatus::Error("boom".into()),
    );
    error_msg.tool_calls = vec![ToolCallRecord::pending(
        "fs",
        "err_op",
        serde_json::json!({}),
    )];
    store.insert_message(&error_msg).unwrap();

    let mut cancelled_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "stopped",
        MessageStatus::Cancelled,
    );
    cancelled_msg.tool_calls = vec![ToolCallRecord::pending(
        "fs",
        "old_crash",
        serde_json::json!({}),
    )];
    store.insert_message(&cancelled_msg).unwrap();

    // Corrupt tool_calls_json on a streaming row must not block status recovery.
    let corrupt_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "corrupt",
        MessageStatus::Streaming,
    );
    store.insert_message(&corrupt_msg).unwrap();
    let conn = Connection::open(&db_path).unwrap();
    // Register stubs for the SQL functions referenced by the V26/V30 `messages_fts_update`
    // trigger so SQLite can prepare the raw UPDATE; the row stays streaming so the
    // trigger body does not run.
    let flags = rusqlite::functions::FunctionFlags::SQLITE_UTF8
        | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
        | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function("shale_fts_text", 1, flags, |ctx| ctx.get::<String>(0))
        .unwrap();
    conn.create_scalar_function("shale_fts_tool_text", 1, flags, |_| Ok(String::new()))
        .unwrap();
    conn.create_scalar_function("shale_fts_attachment_text", 1, flags, |_| Ok(String::new()))
        .unwrap();
    conn.create_scalar_function("shale_fts_is_textual_attachment", 3, flags, |_| Ok(0i64))
        .unwrap();
    conn.create_scalar_function(
        "shale_fts_attachment_entry",
        7,
        flags,
        |_| Ok(String::new()),
    )
    .unwrap();
    struct EmptyJoin;
    impl rusqlite::functions::Aggregate<(), String> for EmptyJoin {
        fn init(&self, _ctx: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<()> {
            Ok(())
        }
        fn step(
            &self,
            _ctx: &mut rusqlite::functions::Context<'_>,
            _acc: &mut (),
        ) -> rusqlite::Result<()> {
            Ok(())
        }
        fn finalize(
            &self,
            _ctx: &mut rusqlite::functions::Context<'_>,
            _acc: Option<()>,
        ) -> rusqlite::Result<String> {
            Ok(String::new())
        }
    }
    conn.create_aggregate_function("shale_fts_join_bounded", 1, flags, EmptyJoin)
        .unwrap();
    conn.execute(
        "UPDATE messages SET tool_calls_json = 'not-json' WHERE id = ?1",
        rusqlite::params![corrupt_msg.id.to_string()],
    )
    .unwrap();

    let cutoff = store.max_message_seq().unwrap();

    // Live turn inserted after startup cutoff must stay untouched.
    let mut live_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "live",
        MessageStatus::Streaming,
    );
    let tc_live = ToolCallRecord::pending("fs", "live_op", serde_json::json!({}));
    live_msg.tool_calls = vec![tc_live.clone()];
    store.insert_message(&live_msg).unwrap();

    assert_eq!(store.recover_interrupted_messages_up_to(cutoff).unwrap(), 3);

    let reloaded_streaming = store.get_message(streaming_msg.id).unwrap();
    assert_eq!(reloaded_streaming.status, MessageStatus::Cancelled);
    assert_eq!(
        reloaded_streaming.tool_calls[0].approval,
        ToolApprovalState::Denied {
            reason: "interrupted".into(),
        }
    );
    assert!(
        reloaded_streaming.tool_calls[0]
            .output
            .as_ref()
            .unwrap()
            .is_error
    );
    assert_eq!(reloaded_streaming.tool_calls[0].finished_at, None);
    assert_eq!(
        reloaded_streaming.tool_calls[1].approval,
        ToolApprovalState::Denied {
            reason: "interrupted".into(),
        }
    );
    assert!(
        reloaded_streaming.tool_calls[1]
            .output
            .as_ref()
            .unwrap()
            .is_error
    );
    assert_eq!(reloaded_streaming.tool_calls[1].finished_at, None);
    assert_eq!(reloaded_streaming.tool_calls[2], tc_finished);
    assert_eq!(reloaded_streaming.tool_calls[3], tc_denied);
    assert_eq!(reloaded_streaming.tool_calls[4], tc_cancelled);

    let reloaded_pending = store.get_message(pending_msg.id).unwrap();
    assert_eq!(reloaded_pending.status, MessageStatus::Cancelled);
    assert_eq!(
        reloaded_pending.tool_calls[0].approval,
        ToolApprovalState::Denied {
            reason: "interrupted".into(),
        }
    );
    assert!(
        reloaded_pending.tool_calls[0]
            .output
            .as_ref()
            .unwrap()
            .is_error
    );

    for untouched in [&complete_msg, &error_msg, &cancelled_msg] {
        let reloaded = store.get_message(untouched.id).unwrap();
        assert_eq!(reloaded.status, untouched.status);
        assert_eq!(reloaded.tool_calls, untouched.tool_calls);
    }

    let reloaded_corrupt_status: String = conn
        .query_row(
            "SELECT status FROM messages WHERE id = ?1",
            rusqlite::params![corrupt_msg.id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reloaded_corrupt_status, "cancelled");

    let reloaded_live = store.get_message(live_msg.id).unwrap();
    assert_eq!(reloaded_live.status, MessageStatus::Streaming);
    assert_eq!(reloaded_live.tool_calls, vec![tc_live]);
    // Repairing the post-cutoff row via `recover_interrupted_messages` works too.
    assert_eq!(store.recover_interrupted_messages().unwrap(), 1);
    let reloaded_live_after = store.get_message(live_msg.id).unwrap();
    assert_eq!(reloaded_live_after.status, MessageStatus::Cancelled);
    assert_eq!(
        reloaded_live_after.tool_calls[0].approval,
        ToolApprovalState::Denied {
            reason: "interrupted".into(),
        }
    );
}

#[test]
fn saving_a_preset_on_a_taken_hotkey_slot_moves_the_slot_591() {
    let store = mem_store();
    let mut holder = store.list_presets().unwrap()[0].clone();
    assert_eq!(holder.hotkey_slot, Some(1));
    // An edit that the window saving the other preset has not seen yet.
    holder.system_prompt = "Newer prompt".into();
    store.upsert_preset(&holder).unwrap();

    let mut taker = store.list_presets().unwrap()[2].clone();
    taker.hotkey_slot = Some(1);
    store.upsert_preset(&taker).unwrap();

    let on_slot: Vec<_> = store
        .list_presets()
        .unwrap()
        .into_iter()
        .filter(|p| p.hotkey_slot == Some(1))
        .map(|p| p.id)
        .collect();
    assert_eq!(on_slot, [taker.id]);
    holder.hotkey_slot = None;
    assert_eq!(store.get_preset(holder.id).unwrap(), holder);
}

#[test]
fn restoring_builtin_prompts_adds_only_the_missing_ones_592() {
    let store = mem_store();
    let builtin_count = shale_core::builtin_prompt_templates().len();
    assert!(store.delete_prompt_template("/explain").unwrap());
    assert!(store.delete_prompt_template("/commit").unwrap());

    let custom = shale_core::PromptTemplate::new("/commit", "My commit", "Write it my way.");
    store.upsert_prompt_template(&custom).unwrap();
    let mut edited = store.get_prompt_template("/review").unwrap();
    edited.body = "Edited review".into();
    store.upsert_prompt_template(&edited).unwrap();

    let (restored, skipped) = store.restore_builtin_prompt_templates().unwrap();
    assert_eq!((restored, skipped), (1, vec!["/commit".to_owned()]));

    let explain = store.get_prompt_template("/explain").unwrap();
    assert_eq!(explain.id, "builtin:explain");
    assert!(explain.is_builtin);
    assert_eq!(
        store.get_prompt_template("/commit").unwrap().body,
        custom.body
    );
    assert_eq!(
        store.get_prompt_template("/review").unwrap().body,
        "Edited review"
    );
    assert_eq!(store.list_prompt_templates().unwrap().len(), builtin_count);
    assert_eq!(
        store.restore_builtin_prompt_templates().unwrap().0,
        0,
        "a second restore has nothing to add"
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
        default_instance: None,
        default_model: Some("gpt-4.1".into()),
        default_params: ModelParams {
            temperature: Some(0.1),
            reasoning_effort: Some(ReasoningEffort::High),
            ..ModelParams::default()
        },
        enabled_mcp_servers: vec!["sqlite".into()],
        fallback: Vec::new(),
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
    // Picking a winner changes nothing but the winner and blind flag.
    store.set_arena_winner(session.id, 0, true).unwrap();
    session.pick_winner_with_blind(0, true).unwrap();
    assert_eq!(store.load_arena_session(session.id).unwrap(), session);
    assert!(store.set_arena_winner(session.id, 2, false).is_err());
    assert!(matches!(
        store.set_arena_winner(shale_core::ArenaSessionId::new(), 0, false),
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(store.load_arena_session(session.id).unwrap(), session);
    let listed = store.list_arena_sessions(10).unwrap();
    assert!(matches!(&listed[..], [Ok(only)] if *only == session));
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
fn conversation_selection_round_trips_and_stays_out_of_json_exports() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conversation = Conversation::new("Bound");
    store.create_conversation(&conversation).unwrap();
    let loaded = store.get_conversation(conversation.id).unwrap();
    assert_eq!(loaded.model_binding, None);
    assert_eq!(loaded.model_params, None);

    let preset_id = PresetId::new();
    let model = shale_core::ModelBinding {
        provider_id: Some(shale_core::ProviderId::new()),
        provider: ProviderKind::OpenAiCompatible,
        model_id: "local-model".into(),
        endpoint: Some(shale_core::EndpointClass::Local),
        scanned_url: Some("http://127.0.0.1:8000/v1".into()),
        chosen_by_user: true,
    };
    let params = ModelParams {
        system_prompt: Some("Private persona".into()),
        ..ModelParams::default()
    };
    store
        .set_conversation_selection(conversation.id, Some(preset_id), &model, &params)
        .unwrap();

    let tree = store.load_tree(conversation.id).unwrap();
    assert_eq!(tree.conversation().preset_id, Some(preset_id));
    assert_eq!(tree.conversation().model_binding.as_ref(), Some(&model));
    assert_eq!(tree.conversation().model_params.as_ref(), Some(&params));

    // A saved copy (the path forks take) keeps the binding.
    let mut copy = tree.conversation().clone();
    copy.id = ConversationId::new();
    store
        .save_tree(&ConversationTree::new(copy.clone()))
        .unwrap();
    assert_eq!(store.get_conversation(copy.id).unwrap(), copy);

    let json = shale_store::export::export_conversation_json(&tree).unwrap();
    assert!(!json.contains("Private persona"));
    assert!(!json.contains("local-model"));

    // A file that names a model and a prompt anyway must not decide where the chat is sent.
    let mut doc: serde_json::Value = serde_json::from_str(&json).unwrap();
    doc["conversation"]["model_binding"] = serde_json::to_value(&model).unwrap();
    doc["conversation"]["model_params"] = serde_json::to_value(&params).unwrap();
    let imported = shale_store::export::parse_conversation_json(&doc.to_string()).unwrap();
    assert_eq!(imported.conversation().model_binding, None);
    assert_eq!(imported.conversation().model_params, None);

    assert!(
        store
            .set_conversation_selection(ConversationId::new(), None, &model, &params)
            .is_err()
    );
}

#[test]
fn folder_setup_is_copied_on_move_and_survives_folder_changes() {
    let store = mem_store();
    let preset_id = PresetId::new();
    let mut folder = Folder::new("Client X", 0);
    folder.instructions = Some("Be brief.".into());
    store.create_folder(&folder).unwrap();
    let initial = FolderSettings::of(&folder);
    store
        .set_folder_setup(
            folder.id,
            &initial,
            &FolderSettings {
                instructions: Some("  Be formal.\n".into()),
                default_preset_id: Some(preset_id),
            },
        )
        .unwrap();
    let saved = store.list_folders().unwrap().remove(0);
    assert_eq!(saved.instructions.as_deref(), Some("Be formal."));
    assert_eq!(saved.default_preset_id, Some(preset_id));

    let chat = Conversation::new("chat");
    store.create_conversation(&chat).unwrap();
    store
        .move_conversation_to_folder(chat.id, Some(folder.id))
        .unwrap();
    let moved = store.get_conversation(chat.id).unwrap();
    assert_eq!(moved.preset_id, Some(preset_id));
    let copy = moved.folder_context.unwrap();
    assert_eq!(copy.folder_name, "Client X");
    assert_eq!(copy.instructions.as_deref(), Some("Be formal."));

    // A window that still shows the first text must not overwrite the second one.
    let other = FolderSettings::new(Some("Be kind."), None);
    let refused = store.set_folder_setup(folder.id, &initial, &other).unwrap();
    let loaded = FolderSettings::of(&saved);
    assert_eq!(refused.as_ref(), Some(&loaded));
    assert_eq!(store.list_folders().unwrap()[0], saved);

    let blank = FolderSettings::new(Some(" "), None);
    let refused = store.set_folder_setup(folder.id, &loaded, &blank).unwrap();
    assert_eq!(refused, None);
    assert_eq!(store.list_folders().unwrap()[0].instructions, None);
    store.delete_folder(folder.id).unwrap();
    let kept = store.load_tree(chat.id).unwrap().conversation().clone();
    assert_eq!(kept.folder_id, None);
    assert_eq!(kept.folder_context, Some(copy));

    store.move_conversation_to_folder(chat.id, None).unwrap();
    let cleared = store.get_conversation(chat.id).unwrap();
    assert_eq!((cleared.folder_context, cleared.preset_id), (None, None));
}

#[test]
fn insert_compacted_branch_validates_conversation_and_skips_empty_bump() {
    let store = mem_store();
    let conv_a = Conversation::new("Conv A");
    let conv_b = Conversation::new("Conv B");
    store.create_conversation(&conv_a).unwrap();
    store.create_conversation(&conv_b).unwrap();

    // Empty message slice returns existing updated_at without bumping it.
    let before = store.get_conversation(conv_a.id).unwrap().updated_at;
    let returned = store.insert_compacted_branch(conv_a.id, &[], None).unwrap();
    let after = store.get_conversation(conv_a.id).unwrap().updated_at;
    assert_eq!(returned, before);
    assert_eq!(after, before);

    // Root message belonging to another conversation is rejected atomically.
    let foreign_root = Message::system(conv_b.id, None, "Wrong conversation summary");
    let err = store
        .insert_compacted_branch(conv_a.id, &[foreign_root], None)
        .expect_err("expected ConversationMismatch");
    assert!(matches!(
        err,
        shale_store::StoreError::Core(shale_core::CoreError::ConversationMismatch {
            expected,
            actual,
            ..
        }) if expected == conv_a.id && actual == conv_b.id
    ));
    assert_eq!(store.load_tree(conv_a.id).unwrap().len(), 0);
}

#[test]
fn settle_interrupted_message_preserves_fallback_metadata_and_clears_unpriced_pricing() {
    use shale_core::{ReplyPricing, default_model_pricing};

    let store = mem_store();
    let conv = Conversation::new("Interrupted fallback");
    store.create_conversation(&conv).unwrap();

    // Case 1: Fallback has explicit pricing -> update provider, model, origin, and pricing.
    let mut priced_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Streaming,
    );
    let primary_pricing =
        ReplyPricing::Rates(default_model_pricing("claude-sonnet-4-20250514").unwrap());
    priced_msg.pricing = Some(primary_pricing);
    store.insert_message(&priced_msg).unwrap();

    let mut settled_priced = priced_msg.clone();
    settled_priced.content = "Partial fallback answer".into();
    settled_priced.provider_id = Some(ProviderKind::OpenAi);
    settled_priced.model_id = Some("gpt-4o-mini".into());
    settled_priced.fallback_from_model = Some("claude-sonnet-4-20250514".into());
    let fallback_pricing = ReplyPricing::Rates(default_model_pricing("gpt-4o-mini").unwrap());
    settled_priced.pricing = Some(fallback_pricing);
    settled_priced.status = MessageStatus::Cancelled;
    assert!(store.settle_interrupted_message(&settled_priced).unwrap());

    let reloaded = store.get_message(priced_msg.id).unwrap();
    assert_eq!(reloaded.provider_id, Some(ProviderKind::OpenAi));
    assert_eq!(reloaded.model_id.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(
        reloaded.fallback_from_model.as_deref(),
        Some("claude-sonnet-4-20250514")
    );
    assert_eq!(reloaded.pricing, Some(fallback_pricing));
    assert_eq!(reloaded.status, MessageStatus::Cancelled);

    // Case 2: Unpriced fallback (pricing = None) must NOT keep the primary model's pricing.
    let mut unpriced_msg = Message::assistant(
        conv.id,
        Some(priced_msg.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Streaming,
    );
    unpriced_msg.pricing = Some(primary_pricing);
    store.insert_message(&unpriced_msg).unwrap();

    let mut settled_unpriced = unpriced_msg.clone();
    settled_unpriced.content = "Local fallback text".into();
    settled_unpriced.provider_id = Some(ProviderKind::Ollama);
    settled_unpriced.model_id = Some("llama3.3:70b".into());
    settled_unpriced.fallback_from_model = Some("claude-sonnet-4-20250514".into());
    settled_unpriced.pricing = None;
    settled_unpriced.status = MessageStatus::Cancelled;
    assert!(store.settle_interrupted_message(&settled_unpriced).unwrap());

    let reloaded_unpriced = store.get_message(unpriced_msg.id).unwrap();
    assert_eq!(reloaded_unpriced.provider_id, Some(ProviderKind::Ollama));
    assert_eq!(reloaded_unpriced.model_id.as_deref(), Some("llama3.3:70b"));
    assert_eq!(
        reloaded_unpriced.fallback_from_model.as_deref(),
        Some("claude-sonnet-4-20250514")
    );
    assert_eq!(reloaded_unpriced.pricing, None);
}

#[test]
fn settle_interrupted_message_persists_error_kind_for_errors_and_clears_for_non_errors() {
    use shale_core::{StopReason, StreamErrorKind};

    let store = mem_store();
    let conv = Conversation::new("Interrupted error kinds");
    store.create_conversation(&conv).unwrap();

    // Case 1: Settling a streaming message with MessageStatus::Error persists error_kind.
    let streaming_err = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "partial",
        MessageStatus::Streaming,
    );
    store.insert_message(&streaming_err).unwrap();

    let mut settled_err = streaming_err.clone();
    settled_err.status = MessageStatus::Error("stream dropped".into());
    settled_err.error_kind = Some(StreamErrorKind::Interrupted);
    assert!(store.settle_interrupted_message(&settled_err).unwrap());

    let reloaded_err = store.get_message(streaming_err.id).unwrap();
    assert_eq!(
        reloaded_err.status,
        MessageStatus::Error("stream dropped".into())
    );
    assert_eq!(reloaded_err.error_kind, Some(StreamErrorKind::Interrupted));

    // Once settled, a subsequent call must not overwrite error_kind.
    let mut second_attempt = settled_err;
    second_attempt.error_kind = Some(StreamErrorKind::Other);
    assert!(!store.settle_interrupted_message(&second_attempt).unwrap());
    assert_eq!(
        store.get_message(streaming_err.id).unwrap().error_kind,
        Some(StreamErrorKind::Interrupted)
    );

    // Case 2: Settling a pending message with a structured StreamErrorKind round-trips it.
    let pending_err = Message::assistant(
        conv.id,
        Some(streaming_err.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Pending,
    );
    store.insert_message(&pending_err).unwrap();

    let mut settled_rate_limited = pending_err.clone();
    settled_rate_limited.status = MessageStatus::Error("HTTP 429".into());
    settled_rate_limited.error_kind = Some(StreamErrorKind::RateLimited {
        retry_after_secs: Some(30),
    });
    assert!(
        store
            .settle_interrupted_message(&settled_rate_limited)
            .unwrap()
    );
    assert_eq!(
        store.get_message(pending_err.id).unwrap().error_kind,
        Some(StreamErrorKind::RateLimited {
            retry_after_secs: Some(30),
        })
    );

    // Case 3: Settling to Error with error_kind = None clears any stale error_kind_json.
    let mut stale_err = Message::assistant(
        conv.id,
        Some(pending_err.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "",
        MessageStatus::Streaming,
    );
    stale_err.error_kind = Some(StreamErrorKind::Overloaded {
        retry_after_secs: Some(5),
    });
    store.insert_message(&stale_err).unwrap();

    let mut cleared_err = stale_err.clone();
    cleared_err.status = MessageStatus::Error("unclassified failure".into());
    cleared_err.error_kind = None;
    assert!(store.settle_interrupted_message(&cleared_err).unwrap());
    let reloaded_cleared_err = store.get_message(stale_err.id).unwrap();
    assert_eq!(
        reloaded_cleared_err.status,
        MessageStatus::Error("unclassified failure".into())
    );
    assert_eq!(reloaded_cleared_err.error_kind, None);

    // Case 4: Settling to non-error statuses (Cancelled / EndedEarly) clears error_kind_json
    // even if either the stored row or the settling message carried an error_kind.
    for (status, incoming_kind) in [
        (MessageStatus::Cancelled, None),
        (MessageStatus::Cancelled, Some(StreamErrorKind::Interrupted)),
        (MessageStatus::EndedEarly(StopReason::OutputLimit), None),
        (
            MessageStatus::EndedEarly(StopReason::ContextWindow),
            Some(StreamErrorKind::ContextTooLong),
        ),
    ] {
        let mut msg = Message::assistant(
            conv.id,
            Some(stale_err.id),
            ProviderKind::OpenAi,
            "gpt-4o",
            "partial text",
            MessageStatus::Streaming,
        );
        msg.error_kind = Some(StreamErrorKind::ProviderRejected);
        store.insert_message(&msg).unwrap();

        let mut settled = msg.clone();
        settled.status = status.clone();
        settled.error_kind = incoming_kind;
        assert!(store.settle_interrupted_message(&settled).unwrap());

        let reloaded = store.get_message(msg.id).unwrap();
        assert_eq!(reloaded.status, status);
        assert_eq!(reloaded.error_kind, None);
    }
}

#[test]
fn save_tree_with_counted_usage_persists_multiple_branch_choices() {
    use std::collections::HashMap;

    let store = mem_store();
    let conv = Conversation::new("Branched counted usage");
    let mut tree = ConversationTree::new(conv.clone());

    let at =
        |secs: i64| Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(secs);
    let user_msg = |parent: Option<MessageId>, text: &str, secs: i64| {
        let mut m = Message::user(conv.id, parent, text);
        m.created_at = at(secs);
        m
    };
    let assistant_msg = |parent: MessageId, text: &str, secs: i64, with_usage: bool| {
        let mut m = Message::assistant(
            conv.id,
            Some(parent),
            ProviderKind::OpenAi,
            "gpt-4o",
            text,
            MessageStatus::Complete,
        );
        m.created_at = at(secs);
        if with_usage {
            m.usage = Some(TokenUsage {
                input_tokens: 1_000,
                output_tokens: 500,
                ..TokenUsage::default()
            });
        }
        m
    };

    // Build a tree with three distinct fork points:
    //   u1 -> a1_first -> u2a -> a2a -> u3a
    //                                -> u3b
    //                  -> u2b -> a2b
    //      -> a1_second
    let u1 = tree.insert_message(user_msg(None, "u1", 0)).unwrap();
    let a1_first = tree
        .insert_message(assistant_msg(u1, "a1 first", 1, true))
        .unwrap();
    let u2a = tree
        .insert_message(user_msg(Some(a1_first), "u2a", 2))
        .unwrap();
    let a2a = tree
        .insert_message(assistant_msg(u2a, "a2a", 3, false))
        .unwrap();
    let u3a = tree.insert_message(user_msg(Some(a2a), "u3a", 4)).unwrap();
    let _u3b = tree.insert_message(user_msg(Some(a2a), "u3b", 5)).unwrap();
    let u2b = tree
        .insert_message(user_msg(Some(a1_first), "u2b", 6))
        .unwrap();
    let _a2b = tree
        .insert_message(assistant_msg(u2b, "a2b", 7, false))
        .unwrap();

    // Select u3a so off-active-path branch choices remember a1_first -> u2a and a2a -> u3a.
    tree.switch_to_branch(u3a).unwrap();
    // Add a sibling under u1 so u1 -> a1_second becomes the active choice while both
    // nested branch choices remain remembered.
    let a1_second = tree
        .insert_message(assistant_msg(u1, "a1 second", 8, true))
        .unwrap();

    let expected_choices: HashMap<MessageId, MessageId> = tree.branch_choices().collect();
    assert_eq!(expected_choices.len(), 3);
    assert_eq!(expected_choices.get(&u1), Some(&a1_second));
    assert_eq!(expected_choices.get(&a1_first), Some(&u2a));
    assert_eq!(expected_choices.get(&a2a), Some(&u3a));

    store
        .save_tree_with_counted_usage(&tree, Some("unsent follow-up"))
        .unwrap();

    let mut reloaded = store.load_tree(conv.id).unwrap();
    let reloaded_choices: HashMap<MessageId, MessageId> = reloaded.branch_choices().collect();
    assert_eq!(reloaded_choices, expected_choices);
    assert_eq!(reloaded.conversation().active_leaf, Some(a1_second));
    assert_eq!(reloaded.switch_sibling(a1_second, -1).unwrap(), u3a);
    assert_eq!(
        store.composer_draft(Some(conv.id)).unwrap().text,
        "unsent follow-up"
    );
    assert_eq!(
        reloaded.get(a1_first).unwrap().usage.unwrap().input_tokens,
        1_000
    );
    assert_eq!(store.compute_cost_summary().unwrap().total_requests, 0);
}
