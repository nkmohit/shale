use super::*;

#[test]
fn import_markdown_roundtrips_shale_markdown_export_with_reasoning_and_models() {
    let (tree, _) = sample_shale_tree_and_json();
    let md = export_conversation_markdown(&tree);

    let store = mem_store();
    let report = store
        .import_auto(md.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Markdown);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 2);

    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries[0].title, "Shale Native Export");

    let imported = store.load_tree(summaries[0].id).unwrap();
    let path = imported.current_active_path();
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].role, Role::User);
    assert_eq!(path[0].content, "Benchmark zero-copy parsing");
    assert_eq!(path[1].role, Role::Assistant);
    assert_eq!(
        path[1].model_id.as_deref(),
        Some("claude-sonnet-4-20250514")
    );
    assert_eq!(path[1].provider_id, Some(ProviderKind::Anthropic));
    assert_eq!(
        path[1].reasoning.as_deref(),
        Some("Compare borrowed slices vs owned Strings.")
    );
    assert_eq!(
        path[1].content,
        "Zero-copy slicing avoids heap churn (quasar_shale_token)."
    );
}

#[test]
fn import_markdown_roundtrip_strips_all_shale_trailers_and_is_stable_across_repeated_roundtrips() {
    let t0 = Utc.with_ymd_and_hms(2026, 6, 10, 12, 0, 0).unwrap();
    let mut conv = Conversation::new("Trailer Roundtrip");
    conv.created_at = t0;
    conv.updated_at = t0 + Duration::minutes(5);
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let mut u1 = Message::user(conv_id, None, "Please inspect these files.");
    u1.created_at = t0 + Duration::seconds(1);
    u1.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "spec.pdf".into(),
        mime_type: "application/pdf".into(),
        kind: AttachmentKind::File,
        size_bytes: 1024,
        path: None,
        data_base64: None,
        blob_sha256: None,
    });
    let u1_id = tree.insert_message(u1).unwrap();

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Partial answer before cancel.",
        MessageStatus::Cancelled,
    );
    a1.created_at = t0 + Duration::seconds(2);
    a1.tool_calls.push(ToolCallRecord::pending(
        "fs",
        "read_file",
        json!({"path": "spec.pdf"}),
    ));
    a1.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    let a1_id = tree.insert_message(a1).unwrap();

    let mut u2 = Message::user(conv_id, Some(a1_id), "Retry that request.");
    u2.created_at = t0 + Duration::seconds(3);
    let u2_id = tree.insert_message(u2).unwrap();

    let mut a2 = Message::assistant(
        conv_id,
        Some(u2_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "Partial answer before error.",
        MessageStatus::Error("upstream timeout\nretry later".into()),
    );
    a2.created_at = t0 + Duration::seconds(4);
    a2.usage = Some(TokenUsage {
        input_tokens: 55,
        output_tokens: 12,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    tree.insert_message(a2).unwrap();

    // First round-trip: export -> import.
    let md1 = export_conversation_markdown(&tree);
    let store1 = mem_store();
    let report1 = store1
        .import_auto(md1.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report1.format, ImportSourceFormat::Markdown);
    assert_eq!(report1.messages_imported, 4);

    let imported1 = store1
        .load_tree(store1.list_conversations().unwrap()[0].id)
        .unwrap();
    let path1 = imported1.current_active_path();
    let expected = [
        "Please inspect these files.",
        "Partial answer before cancel.",
        "Retry that request.",
        "Partial answer before error.",
    ];
    let actual1: Vec<&str> = path1.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(actual1, expected);

    // Second round-trip: export imported tree -> import again (zero compounding).
    let md2 = export_conversation_markdown(&imported1);
    let store2 = mem_store();
    let report2 = store2
        .import_auto(md2.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report2.messages_imported, 4);

    let imported2 = store2
        .load_tree(store2.list_conversations().unwrap()[0].id)
        .unwrap();
    let actual2: Vec<&str> = imported2
        .current_active_path()
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(actual2, expected);
}

#[test]
fn import_markdown_roundtrip_preserves_user_italic_prose_and_code_fences() {
    let t0 = Utc.with_ymd_and_hms(2026, 6, 11, 8, 0, 0).unwrap();
    let mut conv = Conversation::new("Italic Prose Preservation");
    conv.created_at = t0;
    conv.updated_at = t0 + Duration::minutes(1);
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let user_text = concat!(
        "Here is a paragraph.\n\n",
        "_User-authored italic line in the middle._\n\n",
        "And a trailing italic line that looks like a trailer:\n\n",
        "_Tokens: 12 in / 24 out_"
    );
    let mut u1 = Message::user(conv_id, None, user_text);
    u1.created_at = t0 + Duration::seconds(1);
    let u1_id = tree.insert_message(u1).unwrap();

    let assistant_text = concat!(
        "Sure! Here is a fenced example of Shale metadata:\n\n",
        "```markdown\n",
        "<!-- shale:meta:start -->\n",
        "_Tokens: 99 in / 1 out_\n",
        "<!-- shale:meta:end -->\n",
        "```\n\n",
        "_Genuine italic sign-off._"
    );
    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        assistant_text,
        MessageStatus::Complete,
    );
    a1.created_at = t0 + Duration::seconds(2);
    a1.usage = Some(TokenUsage {
        input_tokens: 42,
        output_tokens: 17,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    tree.insert_message(a1).unwrap();

    let md = export_conversation_markdown(&tree);
    let store = mem_store();
    store
        .import_auto(md.as_bytes(), ImportOptions::default())
        .unwrap();

    let imported = store
        .load_tree(store.list_conversations().unwrap()[0].id)
        .unwrap();
    let path = imported.current_active_path();
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].content, user_text);
    assert_eq!(path[1].content, assistant_text);
}

#[test]
fn import_markdown_strips_legacy_unmarked_shale_trailers_while_preserving_prose() {
    let legacy_md = concat!(
        "# Legacy Shale Export\n\n",
        "- **Created:** 2026-04-01 10:00 UTC\n",
        "- **Updated:** 2026-04-01 10:02 UTC\n",
        "- **Models:** gpt-4.1\n",
        "- **Messages:** 4 on exported branch (4 total in conversation)\n\n",
        "---\n\n",
        "## User\n\n",
        "Hello\n\n",
        "_Tokens: 1 in / 2 out_\n\n",
        "More genuine prose after an italic line.\n\n",
        "_Attachments: notes.txt_\n\n",
        "## Assistant · gpt-4.1\n\n",
        "hello\n\n",
        "_Tool call: `search` on `mcp`_\n\n",
        "_(generation cancelled)_\n\n",
        "_Model: gpt-4.1_\n\n",
        "_Tokens: 1000000 in / 0 out_\n\n",
        "## User\n\n",
        "Here is a fenced code block:\n\n",
        "```markdown\n",
        "_Tokens: 5 in / 6 out_\n",
        "```\n\n",
        "## Assistant · gpt-4.1\n\n",
        "Final answer.\n\n",
        "_Normal user italic sign-off._\n\n",
        "_(generation failed: rate limit exceeded)_\n\n",
        "_Tokens: 10 in / 20 out_\n"
    );

    let store = mem_store();
    let report = store
        .import_auto(legacy_md.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Markdown);
    assert_eq!(report.messages_imported, 4);

    let imported = store
        .load_tree(store.list_conversations().unwrap()[0].id)
        .unwrap();
    let path = imported.current_active_path();
    assert_eq!(path.len(), 4);
    assert_eq!(
        path[0].content,
        "Hello\n\n_Tokens: 1 in / 2 out_\n\nMore genuine prose after an italic line."
    );
    assert_eq!(path[1].content, "hello");
    assert_eq!(
        path[2].content,
        "Here is a fenced code block:\n\n```markdown\n_Tokens: 5 in / 6 out_\n```"
    );
    assert_eq!(
        path[3].content,
        "Final answer.\n\n_Normal user italic sign-off._"
    );
}

#[test]
fn import_markdown_bold_turns_preserve_code_blocks_and_unicode() {
    let store = mem_store();
    let md = concat!(
        "# Unicode & Code Blocks 🚀\n\n",
        "**User:** Here is a markdown sample with fake headings inside fences:\n",
        "```markdown\n",
        "## Assistant\n",
        "**User:** Not a real turn!\n",
        "fn main() { println!(\"こんにちは 🌍 مرحبا\"); }\n",
        "```\n\n",
        "**Assistant (gpt-4o):** Looks clean! Here is a tilde-fenced example (quasar_markdown_token):\n",
        "~~~md\n",
        "## User\n",
        "**Assistant:** Still inside tilde fence!\n",
        "~~~\n"
    );

    let report = store
        .import_auto(md.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Markdown);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 2);

    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries[0].title, "Unicode & Code Blocks 🚀");

    let tree = store.load_tree(summaries[0].id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 2);
    assert!(path[0].content.contains("**User:** Not a real turn!"));
    assert!(path[0].content.contains("こんにちは 🌍 مرحبا"));
    assert!(path[1].content.contains("Still inside tilde fence!"));
    assert!(path[1].content.contains("quasar_markdown_token"));
    assert_eq!(path[1].model_id.as_deref(), Some("gpt-4o"));
    assert_eq!(path[1].provider_id, Some(ProviderKind::OpenAi));

    // Re-importing the exact same Markdown is idempotent.
    let second = store
        .import_auto(md.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(second.conversations_imported, 0);
    assert_eq!(second.skipped, 1);
}

#[test]
fn import_jsonl_turn_per_line_ungrouped_and_grouped_by_conversation_id() {
    let store = mem_store();

    let ungrouped = concat!(
        "{\"role\":\"system\",\"content\":\"Be concise.\",\"created_at\":\"2025-07-01T00:00:00Z\"}\n",
        "{\"role\":\"user\",\"content\":\"What is RAII?\",\"created_at\":1751328005}\n",
        "{\"role\":\"assistant\",\"content\":\"Resource Acquisition Is Initialization (quasar_jsonl_token).\",\"model\":\"gpt-4.1\",\"created_at\":1751328010000}\n"
    );

    let rep1 = store
        .import_auto(
            ungrouped,
            ImportOptions {
                default_title: Some("C++ Idioms".into()),
                ..ImportOptions::default()
            },
        )
        .unwrap();
    assert_eq!(rep1.format, ImportSourceFormat::Jsonl);
    assert_eq!(rep1.conversations_imported, 1);
    assert_eq!(rep1.messages_imported, 3);

    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries[0].title, "C++ Idioms");

    // Grouped by conversation_id across interleaved lines
    let grouped = concat!(
        "{\"conversation_id\":\"grp-a\",\"title\":\"Group A\",\"role\":\"user\",\"content\":\"A1\"}\n",
        "{\"conversation_id\":\"grp-b\",\"title\":\"Group B\",\"role\":\"user\",\"content\":\"B1\"}\n",
        "{\"conversation_id\":\"grp-a\",\"role\":\"assistant\",\"content\":\"A2\",\"model\":\"claude-3-5-sonnet\"}\n",
        "{\"conversation_id\":\"grp-b\",\"role\":\"assistant\",\"content\":\"B2\"}\n"
    );

    let rep2 = store
        .import_auto(grouped, ImportOptions::default())
        .unwrap();
    assert_eq!(rep2.format, ImportSourceFormat::Jsonl);
    assert_eq!(rep2.conversations_imported, 2);
    assert_eq!(rep2.messages_imported, 4);
}

#[test]
fn import_jsonl_openai_finetuning_format_and_partial_malformed_line_recovery() {
    let store = mem_store();
    let ft = concat!(
        "{\"title\":\"FT Sample 1\",\"messages\":[{\"role\":\"system\",\"content\":\"Math tutor\"},{\"role\":\"user\",\"content\":\"2+2?\"},{\"role\":\"assistant\",\"content\":\"4\"}]}\n",
        "{broken json line here\n",
        "{\"title\":\"FT Sample 2\",\"messages\":[{\"role\":\"user\",\"content\":\"Capital of Japan?\"},{\"role\":\"assistant\",\"content\":\"Tokyo (quasar_ft_token)\"}]}\n"
    );

    let report = store
        .import_auto(ft.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Jsonl);
    assert_eq!(report.conversations_imported, 2);
    assert_eq!(report.messages_imported, 5);
    assert_eq!(report.skipped, 1);
    assert!(report.warnings.iter().any(|w| w.contains("line 2")));
}

#[test]
fn import_chatgpt_via_auto_file_and_sharded_directory_preserves_backward_compat() {
    let dir = tempdir().unwrap();
    let shard0 = dir.path().join("conversations-000.json");
    let shard1 = dir.path().join("conversations-001.json");
    std::fs::write(&shard0, chatgpt_sample()).unwrap();
    std::fs::write(
        &shard1,
        serde_json::to_string(&json!([
            {
                "conversation_id": "88888888-8888-4888-8888-888888888888",
                "title": "Shard Two Chat",
                "create_time": 1700000100.0,
                "mapping": {
                    "n1": {
                        "id": "n1",
                        "parent": null,
                        "children": [],
                        "message": {
                            "author": { "role": "user" },
                            "create_time": 1700000101.0,
                            "content": { "content_type": "text", "parts": ["Second shard prompt"] }
                        }
                    }
                }
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    // Auto import on directory
    let store_auto = mem_store();
    let rep_auto = store_auto
        .import_auto_path(dir.path(), ImportOptions::default())
        .unwrap();
    assert_eq!(rep_auto.format, ImportSourceFormat::ChatGpt);
    assert_eq!(rep_auto.conversations_imported, 2);
    assert_eq!(rep_auto.messages_imported, 4);

    // Existing legacy ChatGPT API remains 100% backward compatible
    let store_legacy = mem_store();
    let rep_legacy = import_chatgpt_export(&store_legacy, dir.path()).unwrap();
    assert_eq!(rep_legacy.imported_conversations, 2);
    assert_eq!(rep_legacy.imported_messages, 4);
}

#[test]
fn all_eight_imported_formats_are_immediately_searchable_via_fts5() {
    let store = mem_store();
    let (_, shale_json) = sample_shale_tree_and_json();
    let md =
        "# MD FTS\n\n## User\n\nSearch me\n\n## Assistant\n\nFound quasar_markdown_token here.\n";
    let jsonl = "{\"role\":\"user\",\"content\":\"Find quasar_jsonl_token in FTS5\"}\n";

    store
        .import_auto(chatgpt_sample().as_bytes(), ImportOptions::default())
        .unwrap();
    store
        .import_auto(claude_sample().as_bytes(), ImportOptions::default())
        .unwrap();
    store
        .import_auto(
            cherry_indexeddb_sample().as_bytes(),
            ImportOptions::default(),
        )
        .unwrap();
    store
        .import_auto(chatbox_sample().as_bytes(), ImportOptions::default())
        .unwrap();
    store
        .import_auto(
            open_webui_branching_sample().as_bytes(),
            ImportOptions::default(),
        )
        .unwrap();
    store
        .import_auto(shale_json.as_bytes(), ImportOptions::default())
        .unwrap();
    store
        .import_auto(md.as_bytes(), ImportOptions::default())
        .unwrap();
    store
        .import_auto(jsonl.as_bytes(), ImportOptions::default())
        .unwrap();

    for token in [
        "quasar_chatgpt_token",
        "quasar_claude_token",
        "quasar_cherry_token",
        "quasar_chatbox_token",
        "quasar_openwebui_token",
        "quasar_shale_token",
        "quasar_markdown_token",
        "quasar_jsonl_token",
    ] {
        // The JSONL sample has no explicit title, so its importer derives the
        // conversation title from the sole user message; both title and content match.
        let expected_sources = if token == "quasar_jsonl_token" {
            vec![
                shale_core::SearchHitSource::Title,
                shale_core::SearchHitSource::Content,
            ]
        } else {
            vec![shale_core::SearchHitSource::Content]
        };
        let (hits, _) = store.search_messages(token, 10).unwrap();
        let actual_sources: Vec<_> = hits.iter().map(|hit| hit.source).collect();
        assert_eq!(
            actual_sources, expected_sources,
            "unexpected FTS5 hit sources for {token}"
        );
        for hit in &hits {
            assert!(
                hit.snippet.contains(SNIPPET_OPEN)
                    && hit.snippet.contains(token)
                    && hit.snippet.contains(SNIPPET_CLOSE),
                "expected highlighted snippet for {token} ({:?}), got {:?}",
                hit.source,
                hit.snippet
            );
        }
    }
}
