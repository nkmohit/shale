use std::sync::atomic::AtomicBool;

use shale_store::MAX_IMPORT_BYTES;
use shale_store::import_chatgpt::{MAX_CONVERSATION_JSON_VALUES, MAX_CONVERSATION_TEXT_BYTES};

use super::*;

#[test]
fn rejects_empty_whitespace_invalid_utf8_and_zip_inputs() {
    let store = mem_store();

    for empty in [&b""[..], &b"   \n\t\r\n  "[..], &[0xEF, 0xBB, 0xBF]] {
        assert!(matches!(
            detect_import_format(empty),
            Err(StoreError::Import(_))
        ));
        assert!(matches!(
            store.import_auto(empty, ImportOptions::default()),
            Err(StoreError::Import(_))
        ));
    }

    let bad_utf8: &[u8] = &[0xFF, 0xFE, 0xFD, b'{', b'}'];
    assert!(matches!(
        detect_import_format(bad_utf8),
        Err(StoreError::Import(_))
    ));
    assert!(matches!(
        store.import_auto(bad_utf8, ImportOptions::default()),
        Err(StoreError::Import(_))
    ));

    let dir = tempdir().unwrap();
    let zip_path = dir.path().join("archive.zip");
    std::fs::write(&zip_path, b"PK\x03\x04fake").unwrap();
    let err = import_auto_file(&store, &zip_path, ImportOptions::default()).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("zip")));
}

#[test]
fn rejects_malformed_and_truncated_json_cleanly() {
    let store = mem_store();

    let cases: &[&[u8]] = &[
        br#"{"format": "shale.conversation", "version": 1, "conve"#,
        br#"[{"uuid": "1", "chat_messages": [{"sender": "human""#,
        br#"[{"conversation_id": "1", "mapping": {"a": {"parent": null"#,
        br#"{"chat-sessions": [{"id": "1", "messages": ["#,
        br#"[]"#,
        br#"{"unrelated_key": 42}"#,
        b"just some random paragraph with no conversation headings at all",
    ];

    for raw in cases {
        let err = store
            .import_auto(*raw, ImportOptions::default())
            .unwrap_err();
        assert!(
            matches!(err, StoreError::Import(_)),
            "expected StoreError::Import for {:?}, got {err:?}",
            String::from_utf8_lossy(raw)
        );
    }

    // Explicit format override on truncated Claude JSON also returns Import error.
    let truncated_claude = br#"[{"uuid":"1","chat_messages":[{"sender":"human","text":"hi""#;
    let err = store
        .import_auto(
            truncated_claude.as_slice(),
            ImportOptions {
                format_override: Some(ImportSourceFormat::Claude),
                ..ImportOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::Import(_)));

    // All-malformed JSONL fails cleanly.
    let bad_jsonl = "{not json}\n[1,2,3]\n";
    let err = store
        .import_auto(
            bad_jsonl,
            ImportOptions {
                format_override: Some(ImportSourceFormat::Jsonl),
                ..ImportOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::Import(_)));
}

#[test]
fn enforces_max_bytes_bound_across_slice_reader_and_file() {
    let store = mem_store();
    let payload = claude_sample();
    let tight = ImportOptions {
        max_bytes: 64,
        ..ImportOptions::default()
    };

    // Byte slice
    let err_bytes = store
        .import_auto(payload.as_bytes(), tight.clone())
        .unwrap_err();
    assert!(matches!(err_bytes, StoreError::Import(msg) if msg.contains("exceeds maximum")));

    // Streaming reader
    let err_reader = store
        .import_auto_reader(Cursor::new(payload.as_bytes()), tight.clone())
        .unwrap_err();
    assert!(matches!(err_reader, StoreError::Import(msg) if msg.contains("exceeds maximum")));

    // File on disk (checked via metadata before reading)
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("claude.json");
    std::fs::write(&file_path, &payload).unwrap();
    let err_file = store.import_auto_path(&file_path, tight).unwrap_err();
    assert!(matches!(err_file, StoreError::Import(msg) if msg.contains("exceeds maximum")));

    assert!(store.list_conversations().unwrap().is_empty());
}

#[test]
fn enforces_json_nesting_depth_bound_and_handles_escaped_quotes_in_strings() {
    let store = mem_store();

    // Pathologically nested JSON exceeding max_json_depth = 16
    let mut deep = String::new();
    for _ in 0..32 {
        deep.push_str("{\"a\":");
    }
    deep.push('1');
    for _ in 0..32 {
        deep.push('}');
    }

    let err = store
        .import_auto(
            deep.as_bytes(),
            ImportOptions {
                format_override: Some(ImportSourceFormat::CherryStudio),
                max_json_depth: 16,
                ..ImportOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("nesting depth")));

    // String containing escaped backslashes + quotes + many `{` chars must NOT trigger depth limit!
    let braces_in_string = json!({
        "role": "user",
        "content": format!("escaped quote \\\" and slash \\\\ and braces {}", "{".repeat(60))
    })
    .to_string();
    let report = store
        .import_auto(
            braces_in_string.as_bytes(),
            ImportOptions {
                max_json_depth: 8,
                ..ImportOptions::default()
            },
        )
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Jsonl);
    assert_eq!(report.messages_imported, 1);
}

#[test]
fn enforces_max_messages_bound_and_rolls_back_atomically() {
    let store = mem_store();

    // 2 conversations x 3 messages = 6 messages; cap at 4 messages -> entire import rolls back!
    let mut lines = String::new();
    for conv_i in 0..2 {
        for msg_i in 0..3 {
            lines.push_str(
                &json!({
                    "conversation_id": format!("batch-conv-{conv_i}"),
                    "role": if msg_i % 2 == 0 { "user" } else { "assistant" },
                    "content": format!("Message {conv_i}-{msg_i}")
                })
                .to_string(),
            );
            lines.push('\n');
        }
    }

    let err = store
        .import_auto(
            lines.as_bytes(),
            ImportOptions {
                max_messages: 4,
                ..ImportOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("message count")));

    // Atomic rollback: zero conversations persisted!
    assert!(store.list_conversations().unwrap().is_empty());

    // Same atomic rollback guarantee for ChatGPT streaming path!
    let err_cgpt = store
        .import_auto(
            chatgpt_sample().as_bytes(),
            ImportOptions {
                max_messages: 2,
                ..ImportOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err_cgpt, StoreError::Import(msg) if msg.contains("message count")));
    assert!(store.list_conversations().unwrap().is_empty());
}

#[test]
fn normalizes_timestamps_roles_and_warns_on_unknown_roles() {
    let store = mem_store();
    let jsonl = concat!(
        "{\"role\":\"human\",\"content\":\"Seconds ts\",\"created_at\":1700000000}\n",
        "{\"role\":\"alien_role\",\"content\":\"Should be skipped\"}\n",
        "{\"role\":\"AI\",\"content\":\"Millis ts\",\"created_at\":1700000005000}\n",
        "{\"role\":\"user\",\"content\":\"Micros ts\",\"created_at\":1700000010000000}\n",
        "{\"role\":\"claude\",\"content\":\"Nanos ts\",\"created_at\":1700000015000000000}\n",
        "{\"role\":\"user\",\"content\":\"Out of order earlier ts\",\"created_at\":1600000000}\n"
    );

    let report = store
        .import_auto(jsonl.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Jsonl);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 5);
    assert_eq!(report.skipped, 1);
    assert!(report.warnings.iter().any(|w| w.contains("alien_role")));

    let summaries = store.list_conversations().unwrap();
    let tree = store.load_tree(summaries[0].id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 5);
    assert_eq!(path[0].role, Role::User);
    assert_eq!(path[1].role, Role::Assistant);
    assert_eq!(path[2].role, Role::User);
    assert_eq!(path[3].role, Role::Assistant);
    assert_eq!(path[4].role, Role::User);

    // Every timestamp is strictly increasing even though message 5 had an earlier raw timestamp.
    for pair in path.windows(2) {
        assert!(
            pair[1].created_at > pair[0].created_at,
            "expected monotonic timestamps: {:?} vs {:?}",
            pair[0].created_at,
            pair[1].created_at
        );
    }
}

#[test]
fn file_path_import_derives_default_title_from_filename_and_supports_all_input_conversions() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("Design Review 2026.md");
    std::fs::write(
        &md_path,
        "## User\n\nFirst question\n\n## Assistant\n\nFirst answer\n",
    )
    .unwrap();

    let store = mem_store();
    let report = store
        .import_auto(&md_path, ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Markdown);
    assert_eq!(report.conversations_imported, 1);
    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries[0].title, "Design Review 2026");

    // Also exercise ImportInput::reader and Cursor conversion
    let cursor = Cursor::new(b"{\"role\":\"user\",\"content\":\"Cursor input works\"}\n".to_vec());
    let rep2 = store.import_auto(cursor, ImportOptions::default()).unwrap();
    assert_eq!(rep2.format, ImportSourceFormat::Jsonl);
    assert_eq!(rep2.conversations_imported, 1);

    let rep3 = store
        .import_auto(
            ImportInput::reader(Cursor::new(
                "## User\n\nReader input\n\n## Assistant\n\nWorks!\n".as_bytes(),
            )),
            ImportOptions::default(),
        )
        .unwrap();
    assert_eq!(rep3.format, ImportSourceFormat::Markdown);
    assert_eq!(rep3.conversations_imported, 1);
}

#[test]
fn file_backed_sqlite_wal_store_persists_imported_history_across_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("migration.db");

    {
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        let rep = store
            .import_auto(claude_sample().as_bytes(), ImportOptions::default())
            .unwrap();
        assert_eq!(rep.conversations_imported, 2);
        assert_eq!(rep.messages_imported, 4);
    }

    // Reopen fresh handle and confirm WAL durability + FTS5 index persistence.
    let reopened = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(reopened.list_conversations().unwrap().len(), 2);
    let (hits, _) = reopened.search_messages("quasar_claude_token", 5).unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn importing_shale_json_never_adds_usage_or_cost() {
    let source_store = mem_store();
    let conv = Conversation::new("Exported Cost Chat");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Analyze this dataset"))
        .unwrap();
    let mut a1 = Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Analysis complete.",
        MessageStatus::Complete,
    );
    a1.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1.latency = Some(shale_core::ResponseLatency::from_metrics(140, 1_800, 110));
    tree.insert_message(a1).unwrap();
    source_store.save_tree(&tree).unwrap();

    let exported = export_conversation_json(&tree).unwrap();

    // 1. First import into a fresh destination store preserves usage and latency
    //    on the message, but adds no spend because this store did not spend it.
    let dest_store = mem_store();
    let first = dest_store
        .import_auto(exported.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(first.conversations_imported, 1);
    let imported = dest_store.load_tree(conv_id.to_foreign()).unwrap();
    let reply = imported.all_messages().find(|m| m.usage.is_some()).unwrap();
    assert_eq!(reply.usage.unwrap().input_tokens, 1_000_000);
    assert!(reply.latency.is_some());
    let summary_first = dest_store.compute_cost_summary().unwrap();
    assert_eq!(summary_first.total_requests, 0);
    assert_eq!(summary_first.total_usage, TokenUsage::default());
    assert_eq!(summary_first.total_cost_usd, 0.0);

    // 2. Re-importing the same export with skip_existing=false remaps IDs and clears
    //    usage/latency, and still adds no spend.
    for expected_convs in [2usize, 3usize] {
        let dup = dest_store
            .import_auto(
                exported.as_bytes(),
                ImportOptions {
                    skip_existing: false,
                    ..ImportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(dup.conversations_imported, 1);
        assert_eq!(
            dest_store.list_conversations().unwrap().len(),
            expected_convs
        );

        let summary_after = dest_store.compute_cost_summary().unwrap();
        assert_eq!(summary_after.total_requests, 0);
        assert_eq!(summary_after.total_usage, TokenUsage::default());
        assert_eq!(summary_after.total_cost_usd, 0.0);
    }

    // 3. Bulk array containing duplicate copies of the same conversation in a single
    //    transaction with skip_existing=false adds no spend either.
    let bulk_store = mem_store();
    let val: serde_json::Value = serde_json::from_str(&exported).unwrap();
    let bulk_json = serde_json::to_string(&json!([val.clone(), val])).unwrap();
    let bulk_report = bulk_store
        .import_auto(
            bulk_json.as_bytes(),
            ImportOptions {
                skip_existing: false,
                ..ImportOptions::default()
            },
        )
        .unwrap();
    assert_eq!(bulk_report.conversations_imported, 2);
    let bulk_summary = bulk_store.compute_cost_summary().unwrap();
    assert_eq!(bulk_summary.total_requests, 0);
    assert_eq!(bulk_summary.total_usage, TokenUsage::default());
    assert_eq!(bulk_summary.total_cost_usd, 0.0);

    // 4. Message-ID collision under a different conversation ID also remaps and clears
    //    usage/latency, and adds no spend.
    let mut colliding_val: serde_json::Value = serde_json::from_str(&exported).unwrap();
    let new_conv_id = shale_core::ConversationId::new().to_string();
    colliding_val["conversation"]["id"] = json!(new_conv_id);
    if let Some(msgs) = colliding_val["messages"].as_array_mut() {
        for m in msgs {
            m["conversation_id"] = json!(new_conv_id);
        }
    }
    let colliding_json = serde_json::to_string(&colliding_val).unwrap();
    let collide_report = dest_store
        .import_auto(
            colliding_json.as_bytes(),
            ImportOptions {
                skip_existing: false,
                ..ImportOptions::default()
            },
        )
        .unwrap();
    assert_eq!(collide_report.conversations_imported, 1);
    let after_collide = dest_store.compute_cost_summary().unwrap();
    assert_eq!(after_collide.total_requests, 0);
    assert_eq!(after_collide.total_usage, TokenUsage::default());
    assert_eq!(after_collide.total_cost_usd, 0.0);
}

/// A minimal ChatGPT conversation with one visible user message.
fn chatgpt_conversation(index: usize) -> serde_json::Value {
    json!({
        "conversation_id": format!("stream-conv-{index:04}"),
        "title": format!("Streamed #{index}"),
        "create_time": 1_700_000_000.0 + index as f64,
        "mapping": {
            format!("stream-node-{index:04}"): {
                "parent": null,
                "children": [],
                "message": {
                    "author": { "role": "user" },
                    "create_time": 1_700_000_001.0 + index as f64,
                    "content": { "content_type": "text", "parts": [format!("Prompt {index}")] }
                }
            }
        }
    })
}

/// Creates a sparse file one byte over the limit that starts with `prefix`.
fn write_oversized(path: &std::path::Path, prefix: &str) {
    std::fs::write(path, prefix).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(MAX_IMPORT_BYTES as u64 + 1).unwrap();
}

#[test]
fn byte_cap_still_rejects_oversized_whole_file_formats() {
    let store = mem_store();
    let dir = tempdir().unwrap();
    let path = dir.path().join("transcript.md");
    write_oversized(&path, "# Title\n\n## User\nHello\n");

    let err = store
        .import_auto_path(&path, ImportOptions::default())
        .unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("exceeds maximum")));
}

#[test]
fn chatgpt_path_keeps_conversations_committed_before_a_truncated_tail() {
    let store = mem_store();
    let dir = tempdir().unwrap();
    let path = dir.path().join("conversations.json");
    let mut complete: Vec<_> = (0..30).map(chatgpt_conversation).collect();
    // Push the damage past the sniffed prefix so detection cannot see it.
    complete[29]["padding"] = json!("x".repeat(FORMAT_SNIFF_PREFIX_BYTES));
    let mut body = serde_json::to_string(&complete).unwrap();
    body.pop();
    body.push_str(",{\"conversation_id\":\"cut");
    std::fs::write(&path, body).unwrap();

    let mut last_progress = None;
    let err = store
        .import_auto_path_with_progress_cancellable(
            &path,
            ImportOptions::default(),
            &AtomicBool::new(false),
            |report| last_progress = Some(report.conversations_imported),
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("30 conversations imported before the error were kept")
    );
    let StoreError::ImportInterrupted { source, report } = err else {
        panic!("the error must say what was kept: {err}");
    };
    assert!(
        matches!(*source, StoreError::Import(msg) if msg.contains("invalid conversations JSON"))
    );
    assert_eq!(report.conversations_imported, 30);
    assert_eq!(last_progress, Some(30));
    assert_eq!(store.list_conversations().unwrap().len(), 30);
}

#[test]
fn chatgpt_path_accepts_bom_blank_shards_single_objects_and_reports_skips() {
    let dir = tempdir().unwrap();
    let write = |name: &str, body: String| std::fs::write(dir.path().join(name), body).unwrap();
    write("conversations-000.json", " \r\n".to_owned());
    write(
        "conversations-001.json",
        format!("\u{feff}\n{}", json!([chatgpt_conversation(1), 7])),
    );
    write(
        "conversations-002.json",
        chatgpt_conversation(2).to_string(),
    );

    let store = mem_store();
    let report = store
        .import_auto_path(dir.path(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::ChatGpt);
    assert_eq!(report.conversations_imported, 2);
    assert_eq!(report.skipped, 1);
    assert_eq!(
        report.warnings,
        ["skipped malformed ChatGPT conversation entry"]
    );
    assert!(!report.cancelled);

    // Re-importing one bare conversation file finds it already present.
    let again = store
        .import_auto_path(
            dir.path().join("conversations-002.json"),
            ImportOptions::default(),
        )
        .unwrap();
    assert_eq!((again.conversations_imported, again.skipped), (0, 1));
}

#[test]
fn chatgpt_path_with_tightened_limits_stays_bounded_and_atomic() {
    let store = mem_store();
    let dir = tempdir().unwrap();
    let path = dir.path().join("conversations.json");
    let body = json!([chatgpt_conversation(0), chatgpt_conversation(1)]).to_string();
    std::fs::write(&path, body).unwrap();

    let import = |options| store.import_auto_path(&path, options).unwrap_err();
    let err = import(ImportOptions {
        max_messages: 1,
        ..ImportOptions::default()
    });
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("message count")));
    let err = import(ImportOptions {
        max_bytes: 64,
        ..ImportOptions::default()
    });
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("exceeds maximum")));
    assert!(store.list_conversations().unwrap().is_empty());
}

#[test]
fn chatgpt_path_skips_oversized_conversations_by_name_and_imports_the_rest() {
    let store = mem_store();
    let dir = tempdir().unwrap();
    let path = dir.path().join("conversations.json");
    let entry = |index: usize| chatgpt_conversation(index).to_string();
    // More text than the limit, more values than the limit, and more JSON than is ever
    // kept in memory.
    let mut too_much_text = chatgpt_conversation(1);
    too_much_text["padding"] = json!("x".repeat(MAX_CONVERSATION_TEXT_BYTES + 1));
    let mut too_many_values = chatgpt_conversation(2);
    too_many_values["padding"] = json!(vec![0; MAX_CONVERSATION_JSON_VALUES]);
    let too_long = format!(
        "{{\"title\": \"]}}\\\"\", \"padding\": \"{}\"}}",
        "x".repeat(MAX_IMPORT_BYTES)
    );
    let body = format!(
        "[{},\n{too_much_text},{too_many_values},{too_long} , {}]",
        entry(0),
        entry(4)
    );
    std::fs::write(&path, body).unwrap();

    let import = || {
        store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap()
    };
    let report = import();
    assert_eq!((report.conversations_imported, report.skipped), (2, 3));
    assert_eq!(report.warnings.len(), 3, "{:?}", report.warnings);
    assert!(report.warnings[0].starts_with("skipped entry 2 of the file (\"Streamed #1\")"));
    assert!(report.warnings[1].starts_with("skipped entry 3 of the file (\"Streamed #2\")"));
    assert!(report.warnings[2].starts_with("skipped entry 4 of the file: "));

    // Running it again reaches the end as well, and adds nothing.
    let again = import();
    assert_eq!((again.conversations_imported, again.skipped), (0, 5));
    assert_eq!(again.warnings[0], "skipped 2 chats already in Shale");
    assert_eq!(store.count_messages().unwrap(), 2);
}

#[test]
fn crafted_chatgpt_conversation_cannot_multiply_its_text_or_take_quadratic_time() {
    let node = |parent: &str, role: &str, content: serde_json::Value| {
        json!({ "parent": parent, "children": [], "message": {
            "author": { "role": role }, "create_time": 1_700_000_000.0, "content": content
        }})
    };
    let text = |text: &str| json!({ "content_type": "text", "parts": [text] });
    let conversation = |id: &str, mapping: serde_json::Map<String, serde_json::Value>| {
        json!({
            "conversation_id": id,
            "default_model_slug": "m".repeat(1 << 20),
            "mapping": mapping
        })
    };

    // 1,000 replies below 1 MiB of thoughts would store 1 GiB of reasoning.
    let mut repeated = serde_json::Map::new();
    let thoughts = json!({
        "content_type": "thoughts", "thoughts": [{ "content": "t".repeat(1 << 20) }]
    });
    repeated.insert("thoughts".into(), node("", "assistant", thoughts));
    for i in 0..1000 {
        repeated.insert(
            format!("reply{i}"),
            node("thoughts", "assistant", text("a")),
        );
    }
    // Searching the rest again for each of these markers would take many minutes.
    let mut unclosed = serde_json::Map::new();
    let markers = format!("a{}", "\u{E200}".repeat(2 << 20));
    unclosed.insert("reply".into(), node("", "assistant", text(&markers)));

    let store = mem_store();
    let dir = tempdir().unwrap();
    let path = dir.path().join("conversations.json");
    let body = json!([
        chatgpt_conversation(0),
        conversation("repeated", repeated),
        conversation("unclosed", unclosed)
    ]);
    std::fs::write(&path, body.to_string()).unwrap();
    let report = store
        .import_auto_path(&path, ImportOptions::default())
        .unwrap();
    assert_eq!((report.conversations_imported, report.skipped), (2, 1));
    assert!(report.warnings[0].contains("bytes of reasoning"));
    let conversations = store.list_conversations().unwrap();
    let unclosed = conversations
        .iter()
        .find(|c| c.title == "Untitled")
        .unwrap();
    let tree = store.load_tree(unclosed.id).unwrap();
    let reply = tree.all_messages().next().unwrap();
    assert_eq!((reply.content.as_str(), &reply.model_id), ("a", &None));
}
