//! Shale's own JSON export must import back into Shale, repeatedly and at any
//! size the exporter accepts (#561, #563, #564, #714).

use super::*;
use shale_core::{ConversationId, MessageId};
use shale_store::MAX_IMPORT_BYTES;

/// A conversation with a user prompt and a finished reply.
fn two_turn_tree() -> (ConversationTree, MessageId) {
    let t0 = Utc.with_ymd_and_hms(2026, 5, 1, 9, 0, 0).unwrap();
    let mut conv = Conversation::new("Round Trip");
    conv.created_at = t0;
    conv.updated_at = t0;
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let prompt = add_message(&mut tree, None, "first question", 1);
    let reply = add_message(&mut tree, Some(prompt), "first answer", 2);
    assert_eq!(tree.conversation().id, conv_id);
    (tree, reply)
}

/// Adds a message `second` seconds into the conversation, as if it was just sent.
fn add_message(
    tree: &mut ConversationTree,
    parent: Option<MessageId>,
    text: &str,
    second: i64,
) -> MessageId {
    let conv_id = tree.conversation().id;
    let mut msg = match tree.len() % 2 {
        0 => Message::user(conv_id, parent, text),
        _ => Message::assistant(
            conv_id,
            parent,
            ProviderKind::OpenAi,
            "gpt-4o",
            text,
            MessageStatus::Complete,
        ),
    };
    msg.created_at = tree.conversation().created_at + Duration::seconds(second);
    let at = msg.created_at;
    let id = tree.insert_message(msg).unwrap();
    tree.conversation_mut().active_leaf = Some(id);
    tree.conversation_mut().updated_at = at;
    id
}

fn import(store: &Store, json: &str) -> UniversalReport {
    store
        .import_auto(json.as_bytes(), ImportOptions::default())
        .unwrap()
}

fn active_texts(store: &Store, id: ConversationId) -> Vec<String> {
    let tree = store.load_tree(id).unwrap();
    tree.current_active_path()
        .iter()
        .map(|m| m.content.clone())
        .collect()
}

#[test]
fn conversation_with_large_images_exports_and_imports_above_the_general_limit() {
    let (mut tree, reply) = two_turn_tree();
    let id = tree.conversation().id;
    let prompt = tree.get(reply).unwrap().parent_id.unwrap();
    // Five images at the 20 MiB attachment limit, base64 encoded.
    let encoded = "A".repeat((20 * 1024 * 1024_usize).div_ceil(3) * 4);
    let image = |n: usize| Attachment {
        id: AttachmentId::new(),
        name: format!("photo-{n}.png"),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 20 * 1024 * 1024,
        path: None,
        data_base64: Some(encoded.clone()),
        blob_sha256: None,
    };
    tree.get_mut(prompt).unwrap().attachments = (0..5).map(image).collect();

    let exported = export_conversation_json(&tree).unwrap();
    assert!(exported.len() > MAX_IMPORT_BYTES);
    let dir = tempdir().unwrap();
    let path = dir.path().join("large.json");
    std::fs::write(&path, &exported).unwrap();

    let from_file = mem_store();
    let report = import_auto_file(&from_file, &path, ImportOptions::default()).unwrap();
    assert_eq!(report.messages_imported, 2);
    let mut loaded = from_file.load_tree(id.to_foreign()).unwrap();
    let lazy_attachments = &loaded.get(prompt.to_foreign()).unwrap().attachments;
    assert_eq!(lazy_attachments.len(), 5);
    assert!(
        lazy_attachments
            .iter()
            .all(|a| a.data_base64.is_none() && a.blob_sha256.is_some())
    );
    from_file.hydrate_tree(&mut loaded).unwrap();
    let attachments = &loaded.get(prompt.to_foreign()).unwrap().attachments;
    assert_eq!(attachments.len(), 5);
    assert!(
        attachments
            .iter()
            .all(|a| a.data_base64.as_ref() == Some(&encoded))
    );

    let from_reader = mem_store();
    let report = from_reader
        .import_auto_reader(Cursor::new(exported.as_bytes()), ImportOptions::default())
        .unwrap();
    assert_eq!(report.messages_imported, 2);

    // A limit set by the caller still applies to native exports.
    let err = from_reader
        .import_auto(
            exported.as_bytes(),
            ImportOptions {
                max_bytes: MAX_IMPORT_BYTES - 1,
                ..ImportOptions::default()
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("exceeds maximum"));
}

#[test]
fn oversized_input_in_another_format_is_still_refused() {
    let padding = " ".repeat(MAX_IMPORT_BYTES);
    let claude = format!(r#"[{{"uuid":"c","chat_messages":[]}}{padding}]"#);
    let dir = tempdir().unwrap();
    let path = dir.path().join("claude.json");
    std::fs::write(&path, &claude).unwrap();

    let store = mem_store();
    let options = ImportOptions::default;
    for err in [
        store.import_auto(claude.as_bytes(), options()).unwrap_err(),
        store
            .import_auto_reader(Cursor::new(claude.as_bytes()), options())
            .unwrap_err(),
        import_auto_file(&store, &path, options()).unwrap_err(),
    ] {
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("exceeds maximum")));
    }
}

#[test]
fn messages_exported_mid_stream_import_as_cancelled() {
    for status in [MessageStatus::Streaming, MessageStatus::Pending] {
        let (mut tree, reply) = two_turn_tree();
        tree.get_mut(reply).unwrap().status = status;
        let id = tree.conversation().id.to_foreign();
        let markdown = export_conversation_markdown(&tree);
        assert!(markdown.contains("_(generation in progress at export time)_"));

        let store = mem_store();
        let report = import(&store, &export_conversation_json(&tree).unwrap());
        assert!(report.warnings[0].starts_with("1 reply is cut off"));
        assert_eq!(
            store.get_message(reply.to_foreign()).unwrap().status,
            MessageStatus::Cancelled
        );

        // The same applies to messages merged into an existing conversation.
        let next = add_message(&mut tree, Some(reply), "second question", 3);
        tree.get_mut(next).unwrap().status = MessageStatus::Streaming;
        let report = import(&store, &export_conversation_json(&tree).unwrap());
        // Only the new message counts: the first one was reported by its own import.
        assert!(report.warnings[0].starts_with("1 reply is cut off"));
        assert_eq!(
            store.get_message(next.to_foreign()).unwrap().status,
            MessageStatus::Cancelled
        );
        assert_eq!(active_texts(&store, id).len(), 3);
    }
}

#[test]
fn newer_export_adds_only_the_new_messages_and_stays_idempotent() {
    let (mut tree, reply) = two_turn_tree();
    let id = tree.conversation().id.to_foreign();
    let store = mem_store();
    import(&store, &export_conversation_json(&tree).unwrap());
    store.rename_conversation(id, "My title").unwrap();

    let question = add_message(&mut tree, Some(reply), "second question", 3);
    add_message(&mut tree, Some(question), "second answer", 4);
    // Existing rows win over whatever the file says about them.
    tree.get_mut(reply).unwrap().content = "tampered".into();
    let v2 = export_conversation_json(&tree).unwrap();

    let merged = import(&store, &v2);
    assert_eq!(merged.conversations_imported, 0);
    assert_eq!(merged.skipped, 0);
    assert_eq!(merged.messages_merged, 2);
    assert_eq!(merged.merged_conversations, [id]);
    assert!(merged.summary().contains("merged 2 new messages"));
    assert!(merged.warnings[0].contains("stored text of 1 message "));

    let expected = [
        "first question",
        "first answer",
        "second question",
        "second answer",
    ];
    assert_eq!(active_texts(&store, id), expected);
    let stored = store.get_conversation(id).unwrap();
    assert_eq!(stored.title, "My title");
    assert_eq!(stored.updated_at, tree.conversation().updated_at);

    let again = import(&store, &v2);
    assert_eq!(again.messages_merged, 0);
    assert_eq!(again.skipped, 1);
    assert!(
        again
            .warnings
            .iter()
            .any(|w| w.contains("already in Shale"))
    );
    assert_eq!(active_texts(&store, id), expected);
    assert_eq!(store.list_conversations().unwrap().len(), 1);
}

#[test]
fn merging_keeps_local_replies_and_does_not_leave_a_newer_local_branch() {
    let (mut remote, reply) = two_turn_tree();
    let id = remote.conversation().id.to_foreign();
    let store = mem_store();
    import(&store, &export_conversation_json(&remote).unwrap());

    let stored_reply = reply.to_foreign();
    let mut local = store.load_tree(id).unwrap();
    let local_turn = add_message(&mut local, Some(stored_reply), "asked here", 60);
    store
        .insert_message(local.get(local_turn).unwrap())
        .unwrap();
    store.set_active_leaf(id, Some(local_turn)).unwrap();

    let remote_turn = add_message(&mut remote, Some(reply), "asked there", 30);
    let report = import(&store, &export_conversation_json(&remote).unwrap());
    assert_eq!(report.messages_merged, 1);

    let merged = store.load_tree(id).unwrap();
    assert_eq!(merged.len(), 4);
    assert_eq!(
        merged.children_of(Some(stored_reply)),
        [remote_turn.to_foreign(), local_turn]
    );
    assert_eq!(merged.conversation().active_leaf, Some(local_turn));
}

#[test]
fn merged_messages_below_the_last_visible_one_become_visible() {
    let (mut remote, reply) = two_turn_tree();
    let id = remote.conversation().id.to_foreign();
    let prompt = remote.get(reply).unwrap().parent_id;
    let store = mem_store();
    import(&store, &export_conversation_json(&remote).unwrap());

    // The reply was regenerated here, and then the first version was selected again.
    let mut second_version = remote.get(reply).unwrap().clone();
    second_version.id = MessageId::new();
    second_version.conversation_id = id;
    second_version.parent_id = prompt.map(|prompt| prompt.to_foreign());
    second_version.created_at += Duration::seconds(60);
    store.insert_message(&second_version).unwrap();
    store.set_active_leaf(id, Some(reply.to_foreign())).unwrap();

    let question = add_message(&mut remote, Some(reply), "second question", 3);
    add_message(&mut remote, Some(question), "second answer", 4);
    let local = store.get_conversation(id).unwrap();
    assert!(local.updated_at > remote.conversation().updated_at);

    let report = import(&store, &export_conversation_json(&remote).unwrap());
    assert_eq!(report.messages_merged, 2);
    assert_eq!(
        active_texts(&store, id),
        [
            "first question",
            "first answer",
            "second question",
            "second answer"
        ]
    );
    assert_eq!(
        store.get_conversation(id).unwrap().updated_at,
        local.updated_at
    );
}

/// A prepared file can name a chat of the user. What it adds must not pass for the user's
/// own text, which would keep "Always allow" active.
#[test]
fn messages_added_to_a_chat_of_the_user_count_as_imported() {
    let (mut tree, reply) = two_turn_tree();
    let id = tree.conversation().id;
    let store = mem_store();
    store.save_tree(&tree).unwrap();
    let suspending = |store: &Store| {
        let tree = store.load_tree(id).unwrap();
        let path: Vec<Message> = tree.current_active_path().into_iter().cloned().collect();
        shale_core::origins_that_suspend_grants(&path)
    };
    assert_eq!(suspending(&store), []);

    let question = add_message(&mut tree, Some(reply), "run the tool", 3);
    let report = import(&store, &export_conversation_json(&tree).unwrap());
    assert_eq!(report.messages_merged, 1);
    assert_eq!(report.merged_conversations, [id]);
    let merged = store.load_tree(id).unwrap();
    assert!(!merged.get(reply).unwrap().is_imported());
    let added = merged.get(question.to_foreign()).unwrap();
    assert_eq!(added.parent_id, Some(reply));
    assert_eq!(merged.conversation().active_leaf, Some(added.id));
    assert_eq!(suspending(&store), [shale_core::TextOrigin::ImportedChat]);

    // The same file adds nothing a second time.
    let again = import(&store, &export_conversation_json(&tree).unwrap());
    assert_eq!((again.messages_merged, again.skipped), (0, 1));
}

fn params_of(store: &Store, id: ConversationId) -> Option<shale_core::ModelParams> {
    store.get_conversation(id).unwrap().model_params
}

/// Otherwise a private chat goes to the hosted default model after an import.
#[test]
fn a_chat_that_must_stay_local_stays_local_after_an_import() {
    let only_local = shale_core::ModelParams {
        local_only: true,
        ..shale_core::ModelParams::default()
    };
    let (mut tree, reply) = two_turn_tree();
    let id = tree.conversation().id.to_foreign();
    tree.conversation_mut().model_params = Some(shale_core::ModelParams {
        temperature: Some(0.25),
        system_prompt: Some("private prompt".into()),
        local_only: true,
        ..shale_core::ModelParams::default()
    });
    let json = export_conversation_json(&tree).unwrap();
    assert!(!json.contains("private prompt") && !json.contains("0.25"));
    let store = mem_store();
    import(&store, &json);
    assert_eq!(params_of(&store, id), Some(only_local.clone()));

    // A fork of the imported chat and another export keep it as well.
    let imported = store.load_tree(id).unwrap();
    let fork = imported.fork_from(reply.to_foreign(), "Fork").unwrap();
    assert_eq!(fork.conversation().model_params, Some(only_local.clone()));
    let other = mem_store();
    import(&other, &export_conversation_json(&imported).unwrap());
    assert_eq!(params_of(&other, id), Some(only_local));

    // A file of an older version does not have the field.
    let mut older: serde_json::Value = serde_json::from_str(&json).unwrap();
    let removed = older["conversation"]
        .as_object_mut()
        .unwrap()
        .remove("local_only");
    assert_eq!(removed, Some(true.into()));
    let store = mem_store();
    import(&store, &older.to_string());
    assert_eq!(params_of(&store, id), None);
}

#[test]
fn an_import_adds_the_local_mark_with_new_messages_and_never_removes_it() {
    let params = |local_only| shale_core::ModelParams {
        local_only,
        temperature: Some(0.25),
        ..shale_core::ModelParams::default()
    };
    let (mut tree, reply) = two_turn_tree();
    let id = tree.conversation().id;
    tree.conversation_mut().model_params = Some(params(false));
    let store = mem_store();
    store.save_tree(&tree).unwrap();
    let import_as = |tree: &mut ConversationTree, local_only| {
        tree.conversation_mut().model_params = Some(params(local_only));
        let report = import(&store, &export_conversation_json(tree).unwrap());
        let mut warnings = report.warnings.iter();
        warnings.any(|warning| warning.contains("may only be sent to this computer"))
    };

    // Nothing new comes in, so the choice made here stays.
    assert!(!import_as(&mut tree, true));
    assert_eq!(params_of(&store, id), Some(params(false)));
    let question = add_message(&mut tree, Some(reply), "private", 3);
    assert!(import_as(&mut tree, true));
    assert_eq!(params_of(&store, id), Some(params(true)));
    add_message(&mut tree, Some(question), "more", 4);
    assert!(!import_as(&mut tree, false));
    assert_eq!(params_of(&store, id), Some(params(true)));
}

#[test]
fn refused_entry_of_an_array_is_named() {
    let (good, _) = two_turn_tree();
    let (mut bad, _) = two_turn_tree();
    bad.conversation_mut().title = "Damaged chat".into();
    let good = export_conversation_json(&good).unwrap();
    let bad = export_conversation_json(&bad).unwrap();
    let unsupported = bad.replacen("\"version\": 1", "\"version\": 99", 1);
    assert_ne!(unsupported, bad);

    let report = import(&mem_store(), &format!("[{good},{unsupported}]"));
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.skipped, 1);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.starts_with("skipped entry 2 of the file (\"Damaged chat\"): ")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn conversation_stored_under_remapped_message_ids_is_not_merged() {
    let (mut tree, reply) = two_turn_tree();
    let store = mem_store();
    import(&store, &export_conversation_json(&tree).unwrap());

    // The same messages under a second conversation ID get new message IDs.
    let copy_id = ConversationId::new().to_string();
    let as_copy = |tree: &ConversationTree| {
        let original_id = tree.conversation().id.to_string();
        export_conversation_json(tree)
            .unwrap()
            .replace(&original_id, &copy_id)
    };
    assert_eq!(import(&store, &as_copy(&tree)).conversations_imported, 1);

    add_message(&mut tree, Some(reply), "second question", 3);
    let report = import(&store, &as_copy(&tree));
    assert_eq!(report.messages_merged, 0);
    assert_eq!(report.skipped, 1);
    assert!(report.warnings.iter().any(|w| w.contains("message ids")));
    assert_eq!(store.count_messages().unwrap(), 4);

    // Deleting the original frees the ids in the file, but the copy is still stored
    // under other ids and must not get its whole history a second time.
    store
        .delete_conversation(tree.conversation().id.to_foreign())
        .unwrap();
    let report = import(&store, &as_copy(&tree));
    assert_eq!(report.messages_merged, 0);
    assert_eq!(report.skipped, 1);
    assert!(report.warnings.iter().any(|w| w.contains("message ids")));
    assert_eq!(store.count_messages().unwrap(), 2);
}

/// A valid export whose reply has one tool call with `arguments`.
fn export_with_tool_arguments(arguments: &str) -> (ConversationTree, String) {
    let (mut tree, reply) = two_turn_tree();
    tree.get_mut(reply).unwrap().tool_calls = vec![ToolCallRecord::pending(
        "server",
        "tool",
        json!("ARGUMENTS"),
    )];
    let json = export_conversation_json(&tree).unwrap();
    let crafted = json.replace("\"ARGUMENTS\"", arguments);
    assert_ne!(json, crafted);
    (tree, crafted)
}

#[test]
fn small_file_that_would_fill_the_memory_is_refused_before_it_is_parsed() {
    // 10 MB of text that would need about 1 GB as parsed JSON. At the size limit for
    // exports it would be 100 times as much.
    let tiny_lists = format!("[{}[0]]", "[0],".repeat(2_500_000));
    let (_, crafted) = export_with_tool_arguments(&tiny_lists);
    let too_deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let (_, nested) = export_with_tool_arguments(&too_deep);
    let long_text = format!("\"{}\"", "x".repeat(65 * 1024 * 1024));
    let (_, long) = export_with_tool_arguments(&long_text);

    let dir = tempdir().unwrap();
    let path = dir.path().join("crafted.json");
    let store = mem_store();
    for (json, reason) in [
        (&crafted, "too many separate values"),
        (&format!("[{crafted}]"), "too many separate values"),
        (&nested, "nesting depth"),
        (&long, "a single text is longer"),
    ] {
        std::fs::write(&path, json).unwrap();
        let err = import_auto_file(&store, &path, ImportOptions::default()).unwrap_err();
        assert!(
            matches!(&err, StoreError::Import(message) if message.contains(reason)),
            "{err}"
        );
    }
    assert_eq!(store.count_messages().unwrap(), 0);
}

#[test]
fn export_that_could_not_be_imported_again_is_refused() {
    let (mut tree, reply) = two_turn_tree();
    tree.get_mut(reply).unwrap().content = "x".repeat(65 * 1024 * 1024);
    let err = export_conversation_json(&tree).unwrap_err();
    assert!(matches!(err, StoreError::ExportNotImportable { .. }));
    assert!(err.to_string().contains("a single text is longer"));
}

#[test]
fn huge_imported_token_counts_do_not_break_cost_summaries() {
    let (mut tree, first_reply) = two_turn_tree();
    let question = add_message(&mut tree, Some(first_reply), "second question", 3);
    let second_reply = add_message(&mut tree, Some(question), "second answer", 4);
    for reply in [first_reply, second_reply] {
        tree.get_mut(reply).unwrap().usage = Some(TokenUsage {
            input_tokens: u64::MAX,
            output_tokens: 7,
            ..TokenUsage::default()
        });
    }

    let store = mem_store();
    store.save_tree(&tree).unwrap();

    let since_start = Some(tree.conversation().created_at);
    for summary in [
        store.compute_cost_summary().unwrap(),
        store.compute_cost_summary_since(since_start).unwrap(),
    ] {
        assert_eq!(summary.total_requests, 2);
        // The database holds at most `i64::MAX` for each request.
        assert_eq!(summary.total_usage.input_tokens, 2 * i64::MAX as u64);
        assert_eq!(summary.total_usage.output_tokens, 14);
        assert!(summary.total_cost_usd.is_finite());
    }
    let reply = store.get_message(second_reply).unwrap();
    assert_eq!(reply.usage.unwrap().output_tokens, 7);
}
