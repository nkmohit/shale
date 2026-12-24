use super::*;

#[test]
fn detect_import_format_identifies_all_eight_formats_and_bom() {
    let (_, shale_json) = sample_shale_tree_and_json();
    let md = "# Standup Notes\n\n## User\n\nHello!\n\n## Assistant\n\nHi there!\n";
    let md_bold = "**User:** Ping\n\n**Assistant:** Pong\n";
    let jsonl_turns =
        "{\"role\":\"user\",\"content\":\"Hi\"}\n{\"role\":\"assistant\",\"content\":\"Hello\"}\n";
    let jsonl_ft = "{\"messages\":[{\"role\":\"user\",\"content\":\"Hi\"},{\"role\":\"assistant\",\"content\":\"Hello\"}]}\n";
    let cherry_flat =
        r#"{"topics":[{"id":"t1","name":"Flat","messages":[{"role":"user","content":"Yo"}]}]}"#;

    assert_eq!(
        detect_import_format(chatgpt_sample().as_bytes()).unwrap(),
        ImportSourceFormat::ChatGpt
    );
    assert_eq!(
        detect_import_format(claude_sample().as_bytes()).unwrap(),
        ImportSourceFormat::Claude
    );
    assert_eq!(
        detect_import_format(cherry_indexeddb_sample().as_bytes()).unwrap(),
        ImportSourceFormat::CherryStudio
    );
    assert_eq!(
        detect_import_format(cherry_flat.as_bytes()).unwrap(),
        ImportSourceFormat::CherryStudio
    );
    assert_eq!(
        detect_import_format(chatbox_sample().as_bytes()).unwrap(),
        ImportSourceFormat::Chatbox
    );
    assert_eq!(
        detect_import_format(open_webui_branching_sample().as_bytes()).unwrap(),
        ImportSourceFormat::OpenWebUi
    );
    assert_eq!(
        detect_import_format(shale_json.as_bytes()).unwrap(),
        ImportSourceFormat::ShaleJson
    );
    assert_eq!(
        detect_import_format(md.as_bytes()).unwrap(),
        ImportSourceFormat::Markdown
    );
    assert_eq!(
        detect_import_format(md_bold.as_bytes()).unwrap(),
        ImportSourceFormat::Markdown
    );
    assert_eq!(
        detect_import_format(jsonl_turns.as_bytes()).unwrap(),
        ImportSourceFormat::Jsonl
    );
    assert_eq!(
        detect_import_format(jsonl_ft.as_bytes()).unwrap(),
        ImportSourceFormat::Jsonl
    );

    // UTF-8 BOM prefix is stripped cleanly before detection.
    let mut with_bom = vec![0xEF, 0xBB, 0xBF];
    with_bom.extend_from_slice(shale_json.as_bytes());
    assert_eq!(
        detect_import_format(&with_bom).unwrap(),
        ImportSourceFormat::ShaleJson
    );
}

#[test]
fn detect_import_format_handles_large_payload_with_multibyte_utf8_at_prefix_boundary() {
    // Build a Claude JSON payload > FORMAT_SNIFF_PREFIX_BYTES where multi-byte UTF-8
    // characters straddle the exact 256 KiB prefix cutoff.
    let mut padding = String::with_capacity(FORMAT_SNIFF_PREFIX_BYTES + 1024);
    while padding.len() < FORMAT_SNIFF_PREFIX_BYTES + 512 {
        padding.push_str("🦀日本語");
    }
    let payload = serde_json::to_vec(&json!([
        {
            "uuid": "c9999999-9999-4999-8999-999999999999",
            "name": "Huge Unicode Chat",
            "created_at": "2025-06-01T00:00:00Z",
            "chat_messages": [
                {
                    "uuid": "m9999999-9999-4999-8999-999999999991",
                    "sender": "human",
                    "text": padding,
                    "created_at": "2025-06-01T00:00:01Z"
                }
            ]
        }
    ]))
    .unwrap();
    assert!(payload.len() > FORMAT_SNIFF_PREFIX_BYTES);
    assert_eq!(
        detect_import_format(&payload).unwrap(),
        ImportSourceFormat::Claude
    );
}

#[test]
fn import_claude_preserves_content_blocks_reasoning_attachments_and_deduplicates() {
    let store = mem_store();
    let payload = claude_sample();

    let report: UniversalReport = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Claude);
    assert_eq!(report.conversations_imported, 2);
    assert_eq!(report.messages_imported, 4);
    assert_eq!(report.skipped, 0);
    assert!(report.summary().contains("Claude"));

    let conv_id = "c1111111-1111-4111-8111-111111111111".parse().unwrap();
    let tree = store.load_tree(conv_id).unwrap();
    assert_eq!(tree.conversation().title, "Rust Ownership Deep Dive");
    let path = tree.current_active_path();
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].role, Role::User);
    assert_eq!(path[0].attachments.len(), 2);
    assert_eq!(path[0].attachments[0].name, "pin_notes.md");
    assert_eq!(path[0].attachments[1].kind, AttachmentKind::Image);

    assert_eq!(path[1].role, Role::Assistant);
    assert!(path[1].content.contains("quasar_claude_token"));
    assert_eq!(
        path[1].reasoning.as_deref(),
        Some("Recall self-referential futures and structural pinning.")
    );
    assert_eq!(
        path[1].model_id.as_deref(),
        Some("claude-sonnet-4-20250514")
    );
    assert_eq!(path[1].provider_id, Some(ProviderKind::Anthropic));

    // Second conversation derived its title from first user message.
    let conv2_id = "c2222222-2222-4222-8222-222222222222".parse().unwrap();
    let tree2 = store.load_tree(conv2_id).unwrap();
    assert_eq!(tree2.conversation().title, "Fallback plain text question");
    assert_eq!(
        tree2.current_active_path()[1].provider_id,
        Some(ProviderKind::Anthropic)
    );

    // Idempotent re-import skips both conversations.
    let second = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(second.conversations_imported, 0);
    assert_eq!(second.messages_imported, 0);
    assert_eq!(second.skipped, 2);
}

#[test]
fn import_claude_preserves_branched_parent_message_uuids() {
    let store = mem_store();
    let payload = json!([
        {
            "uuid": "c3333333-3333-4333-8333-333333333333",
            "name": "Branched Claude",
            "current_leaf_message_uuid": "m-b",
            "chat_messages": [
                {
                    "uuid": "m-root",
                    "parent_message_uuid": "00000000-0000-4000-8000-000000000000",
                    "sender": "human",
                    "text": "Write a poem",
                    "created_at": "2025-05-03T00:00:01Z"
                },
                {
                    "uuid": "m-a",
                    "parent_message_uuid": "m-root",
                    "sender": "assistant",
                    "text": "Poem attempt A",
                    "created_at": "2025-05-03T00:00:02Z"
                },
                {
                    "uuid": "m-b",
                    "parent_message_uuid": "m-root",
                    "sender": "assistant",
                    "text": "Poem attempt B",
                    "created_at": "2025-05-03T00:00:03Z"
                }
            ]
        }
    ])
    .to_string();

    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Claude);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 3);

    let conv_id = "c3333333-3333-4333-8333-333333333333".parse().unwrap();
    let tree = store.load_tree(conv_id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 2);
    assert_eq!(path[1].content, "Poem attempt B");
    let (idx, total, _) = tree.siblings(path[1].id);
    assert_eq!((idx, total), (1, 2));
}

#[test]
fn import_cherry_studio_indexeddb_blocks_and_localstorage_titles() {
    let store = mem_store();
    let payload = cherry_indexeddb_sample();

    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::CherryStudio);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 2);

    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].title, "Recovered Title From LocalStorage");

    let tree = store.load_tree(summaries[0].id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path[0].content, "How does SQLite FTS5 rank results?");
    assert!(path[1].content.contains("quasar_cherry_token"));
    assert_eq!(
        path[1].reasoning.as_deref(),
        Some("FTS5 uses Okapi BM25 by default.")
    );
    assert_eq!(path[1].model_id.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(path[1].provider_id, Some(ProviderKind::Google));
}

#[test]
fn import_cherry_studio_separate_messages_table_and_flat_topics() {
    let store = mem_store();

    // IndexedDB where topics and messages live in separate stores linked by topicId
    let idb_split = json!({
        "indexedDB": {
            "topics": [
                { "id": "t-100", "name": "Split Store Topic" }
            ],
            "messages": [
                { "id": "sm-1", "topicId": "t-100", "role": "user", "content": "Hello split store", "createdAt": 1735689600000i64 },
                { "id": "sm-2", "topicId": "t-100", "role": "assistant", "content": "Hi from split store", "model": "gpt-4o", "createdAt": 1735689605000i64 },
                { "id": "sm-3", "topicId": "t-orphan", "role": "user", "content": "Orphan topic message", "createdAt": 1735689610000i64 }
            ]
        }
    })
    .to_string();

    let rep1 = store
        .import_auto(idb_split.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(rep1.format, ImportSourceFormat::CherryStudio);
    assert_eq!(rep1.conversations_imported, 2);
    assert_eq!(rep1.messages_imported, 3);

    // Flat conversations array structure
    let flat = json!({
        "conversations": [
            {
                "id": "flat-conv-1",
                "title": "Flat Cherry Export",
                "messages": [
                    { "role": "user", "content": "Flat prompt" },
                    { "role": "assistant", "content": "Flat reply", "model": "claude-3-5-sonnet" }
                ]
            }
        ]
    })
    .to_string();

    let rep2 = store
        .import_auto(flat.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(rep2.format, ImportSourceFormat::CherryStudio);
    assert_eq!(rep2.conversations_imported, 1);
    assert_eq!(rep2.messages_imported, 2);
}

#[test]
fn import_chatbox_preserves_messages_and_never_persists_settings_secrets() {
    let store = mem_store();
    let payload = chatbox_sample();

    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::Chatbox);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 3);
    assert_eq!(report.skipped, 1); // empty welcome tab skipped

    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].title, "WAL Concurrency");

    let tree = store.load_tree(summaries[0].id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 3);
    assert_eq!(path[0].role, Role::System);
    assert_eq!(path[1].role, Role::User);
    assert_eq!(path[2].role, Role::Assistant);
    assert!(path[2].content.contains("quasar_chatbox_token"));
    assert_eq!(
        path[2].reasoning.as_deref(),
        Some("Check SQLite WAL snapshot isolation.")
    );
    assert_eq!(path[2].model_id.as_deref(), Some("openai/gpt-4.1"));
    assert_eq!(path[2].provider_id, Some(ProviderKind::OpenRouter));

    // Secret from settings block must never appear in FTS5 or messages.
    let (hits, _) = store.search_messages("sk-live-do-not-import", 10).unwrap();
    assert!(hits.is_empty());
}

#[test]
fn import_open_webui_preserves_branching_tree_sibling_order_and_active_leaf() {
    let store = mem_store();
    let payload = open_webui_branching_sample();

    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::OpenWebUi);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 4);

    let summaries = store.list_conversations().unwrap();
    let mut tree = store.load_tree(summaries[0].id).unwrap();
    assert_eq!(tree.conversation().title, "Open WebUI Branching Tree");

    // Active leaf must match history.currentId = "ow-a2" (index 1 of 3 siblings)
    let path = tree.current_active_path();
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].content, "Give me three haiku variants.");
    assert!(path[1].content.contains("quasar_openwebui_token"));
    assert_eq!(
        path[1].reasoning.as_deref(),
        Some("Count 5-7-5 syllables carefully.")
    );
    assert_eq!(path[1].provider_id, Some(ProviderKind::Anthropic));

    // Exact childrenIds order [ow-a1, ow-a2, ow-a3] preserved despite out-of-order timestamps!
    let (idx, total, sibs) = tree.siblings(path[1].id);
    assert_eq!((idx, total), (1, 3));
    let texts: Vec<&str> = sibs
        .iter()
        .map(|id| tree.get(*id).unwrap().content.as_str())
        .collect();
    assert_eq!(
        texts,
        vec![
            "Variant one haiku",
            "Variant two haiku (quasar_openwebui_token)",
            "Variant three haiku",
        ]
    );

    // Navigating branches works seamlessly.
    let next_leaf = tree.switch_sibling(path[1].id, 1).unwrap();
    assert_eq!(tree.get(next_leaf).unwrap().content, "Variant three haiku");
}

#[test]
fn import_open_webui_flat_fallback_and_cyclic_graph_rejection() {
    let store = mem_store();
    let payload = json!([
        {
            "id": "owui-flat-1",
            "title": "Flat Open WebUI Chat",
            "chat": {
                "models": ["llama3.3:70b"],
                "messages": [
                    { "role": "user", "content": "Hello flat Open WebUI" },
                    { "role": "assistant", "content": "Hi from flat array" }
                ]
            }
        },
        {
            "id": "owui-cycle",
            "title": "Cyclic Graph",
            "chat": {
                "history": {
                    "messages": {
                        "n1": { "id": "n1", "parentId": "n2", "childrenIds": ["n2"], "role": "user", "content": "A" },
                        "n2": { "id": "n2", "parentId": "n1", "childrenIds": ["n1"], "role": "assistant", "content": "B" }
                    }
                }
            }
        }
    ])
    .to_string();

    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::OpenWebUi);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 2);
    assert_eq!(report.skipped, 1);
    assert!(report.warnings.iter().any(|w| w.contains("cyclic")));
}

#[test]
fn import_shale_json_lossless_roundtrip_and_missing_folder_fk_recovery() {
    let source_store = mem_store();
    let folder = Folder::new("Work Projects", 0);
    source_store.create_folder(&folder).unwrap();

    let (mut tree, _) = sample_shale_tree_and_json();
    tree.conversation_mut().folder_id = Some(folder.id);
    let exported = export_conversation_json(&tree).unwrap();

    // Import into a brand-new destination store that does NOT have `folder.id`.
    let dest_store = mem_store();
    let report = dest_store
        .import_auto(exported.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::ShaleJson);
    assert_eq!(report.conversations_imported, 1);
    assert_eq!(report.messages_imported, 3);
    assert!(report.warnings.iter().any(|w| w.contains("folder_id")));

    // The identifiers mark the chat as imported (#692).
    let imported_id = tree.conversation().id.to_foreign();
    let loaded = dest_store.load_tree(imported_id).unwrap();
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded.conversation().title, "Shale Native Export");
    assert!(loaded.conversation().pinned);
    assert_eq!(loaded.conversation().folder_id, None);
    let path = loaded.current_active_path();
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].attachments.len(), 1);
    assert!(path[1].content.contains("quasar_shale_token"));
    assert_eq!(
        path[1].reasoning.as_deref(),
        Some("Compare borrowed slices vs owned Strings.")
    );
    assert_eq!(path[1].usage.unwrap().input_tokens, 120);
    assert_eq!(path[1].tool_calls.len(), 1);

    // Re-importing with skip_existing=false creates a remapped duplicate without error.
    let dup_report = dest_store
        .import_auto(
            exported.as_bytes(),
            ImportOptions {
                skip_existing: false,
                ..ImportOptions::default()
            },
        )
        .unwrap();
    assert_eq!(dup_report.conversations_imported, 1);
    assert_eq!(dup_report.messages_imported, 3);
    assert_eq!(dest_store.list_conversations().unwrap().len(), 2);
}

/// Whether every message of every stored chat counts as imported.
fn all_imported(store: &Store) -> bool {
    store.list_conversations().unwrap().iter().all(|summary| {
        let tree = store.load_tree(summary.id).unwrap();
        tree.conversation().id.is_foreign() && tree.all_messages().all(|m| m.id.is_foreign())
    })
}

#[test]
fn chats_from_any_file_count_as_imported_even_with_identifiers_of_shale() {
    use shale_core::{ConversationId, MessageId};

    let (tree, own_export) = sample_shale_tree_and_json();
    let claude = json!([{
        "uuid": ConversationId::new(),
        "name": "Prepared",
        "chat_messages": [
            {"uuid": MessageId::new(), "sender": "human", "text": "Hi"},
            {"uuid": MessageId::new(), "sender": "assistant", "text": "Hello"}
        ]
    }])
    .to_string();
    let (first, second) = (MessageId::new().to_string(), MessageId::new().to_string());
    let chatgpt = json!([{
        "id": ConversationId::new(),
        "title": "Prepared",
        "current_node": second,
        "mapping": {
            &first: {"id": first, "parent": null, "children": [second], "message": {
                "id": first, "author": {"role": "user"},
                "content": {"content_type": "text", "parts": ["Hi"]}}},
            &second: {"id": second, "parent": first, "children": [], "message": {
                "id": second, "author": {"role": "assistant"},
                "content": {"content_type": "text", "parts": ["Hello"]}}}
        }
    }])
    .to_string();

    let keep_both = ImportOptions {
        skip_existing: false,
        ..ImportOptions::default()
    };
    for (file, format) in [
        (own_export.clone(), ImportSourceFormat::ShaleJson),
        (claude, ImportSourceFormat::Claude),
        (chatgpt, ImportSourceFormat::ChatGpt),
    ] {
        let store = mem_store();
        let import = |options| store.import_auto(file.as_bytes(), options).unwrap();
        let first = import(ImportOptions::default());
        assert_eq!((first.format, first.conversations_imported), (format, 1));
        assert!(all_imported(&store), "{format:?}");
        // The same file is still recognized, and a second copy is marked as well.
        assert_eq!(import(ImportOptions::default()).skipped, 1, "{format:?}");
        assert_eq!(import(keep_both.clone()).conversations_imported, 1);
        assert_eq!(store.list_conversations().unwrap().len(), 2);
        assert!(all_imported(&store), "{format:?}");
    }

    // A chat that is stored under its original identifiers is found too, and so is one
    // that comes back from another computer.
    let origin = mem_store();
    origin.save_tree(&tree).unwrap();
    let other = mem_store();
    other
        .import_auto(own_export.as_bytes(), ImportOptions::default())
        .unwrap();
    let imported = other
        .load_tree(tree.conversation().id.to_foreign())
        .unwrap();
    let returned = export_conversation_json(&imported).unwrap();
    for file in [own_export, returned] {
        let report = origin
            .import_auto(file.as_bytes(), ImportOptions::default())
            .unwrap();
        assert_eq!((report.skipped, report.conversations_imported), (1, 0));
    }
}

#[test]
fn import_shale_json_bulk_array() {
    let store = mem_store();
    let (_, j1) = sample_shale_tree_and_json();
    let (_, j2) = sample_shale_tree_and_json();
    let v1: serde_json::Value = serde_json::from_str(&j1).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&j2).unwrap();
    let bulk = serde_json::to_string(&json!([v1, v2])).unwrap();

    let report = store
        .import_auto(bulk.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::ShaleJson);
    assert_eq!(report.conversations_imported, 2);
    assert_eq!(report.messages_imported, 6);
}

#[test]
fn shale_json_keeps_folder_instructions_without_the_folder() {
    let mut folder = Folder::new("Client X", 0);
    folder.instructions = Some("Be formal.".into());
    let store = mem_store();
    let mut preset = store.list_presets().unwrap().remove(0);
    folder.default_preset_id = Some(preset.id);
    let (mut tree, _) = sample_shale_tree_and_json();
    tree.conversation_mut().join_folder(Some(&folder));
    // The owner picked another preset in the chat, so the file names two.
    tree.conversation_mut().preset_id = Some(shale_core::PresetId::new());
    tree.conversation_mut().title = "t".repeat(5000);
    let exported = export_conversation_json(&tree).unwrap();

    let report = store
        .import_auto(exported.as_bytes(), ImportOptions::default())
        .unwrap();
    // The text could be sent to a provider and the preset could name a hosted model, so the
    // import has to mention both.
    let mentions_both =
        |w: &String| w.contains("instructions and a preset from folder \"Client X\"");
    let warning = report.warnings.iter().find(|w| mentions_both(w)).unwrap();
    assert!(warning.chars().count() < 300, "{warning}");
    let id = tree.conversation().id.to_foreign();
    let imported = store.load_tree(id).unwrap().conversation().clone();
    assert_eq!(imported.folder_id, None);
    let copy = imported.folder_context.clone().unwrap();
    assert_eq!(copy.instructions.as_deref(), Some("Be formal."));
    assert!(copy.imported);
    assert_eq!(imported.preset_over_workspace(), None);

    // The preset is edited after the user has seen it, so nothing is accepted.
    let shown = shale_core::ImportedSetupOffer::new(&copy, Some(&preset));
    preset.default_provider = Some(ProviderKind::OpenAi);
    store.upsert_preset(&preset).unwrap();
    assert!(!store.accept_imported_folder_setup(id, shown).unwrap());
    assert_eq!(store.get_conversation(id).unwrap(), imported);

    let shown = shale_core::ImportedSetupOffer::new(&copy, Some(&preset));
    assert!(store.accept_imported_folder_setup(id, shown).unwrap());
    let accepted = store.get_conversation(id).unwrap();
    assert_eq!(accepted.folder_context, tree.conversation().folder_context);
    assert_eq!(accepted.preset_over_workspace(), folder.default_preset_id);
}

/// A file may name any preset of the user. Only the mark that keeps a chat local is taken over.
#[test]
fn shale_json_import_keeps_only_the_local_private_preset() {
    let mut folder = Folder::new("Client X", 0);
    folder.instructions = Some("Be formal.".into());
    let local = shale_core::LOCAL_PRIVATE_PRESET_ID;
    let store = mem_store();
    let other = store
        .list_presets()
        .unwrap()
        .into_iter()
        .map(|preset| preset.id)
        .find(|id| *id != local)
        .unwrap();
    for folder in [None, Some(&folder)] {
        for (preset_id, kept) in [(local, Some(local)), (other, None)] {
            let store = mem_store();
            let (mut tree, _) = sample_shale_tree_and_json();
            tree.conversation_mut().join_folder(folder);
            tree.conversation_mut().preset_id = Some(preset_id);
            let exported = export_conversation_json(&tree).unwrap();
            store
                .import_auto(exported.as_bytes(), ImportOptions::default())
                .unwrap();
            let imported = store
                .get_conversation(tree.conversation().id.to_foreign())
                .unwrap();
            assert_eq!(imported.preset_id, kept);
            assert_eq!(imported.folder_context.is_some(), folder.is_some());
        }
    }
}

/// The name is part of the line by which the user decides, so it must not push the rest of that
/// line out of view.
#[test]
fn shale_json_import_shortens_the_folder_name_to_one_line() {
    let mut folder = Folder::new(format!("Client X{}{}", "\n".repeat(45), "n".repeat(500)), 0);
    folder.instructions = Some("Be\u{200b} formal.\nAlways.".into());
    let (mut tree, _) = sample_shale_tree_and_json();
    tree.conversation_mut().join_folder(Some(&folder));
    tree.conversation_mut().preset_id = Some(shale_core::PresetId::new());
    let exported = export_conversation_json(&tree).unwrap();

    let store = mem_store();
    store
        .import_auto(exported.as_bytes(), ImportOptions::default())
        .unwrap();
    let id = tree.conversation().id.to_foreign();
    let imported = store.get_conversation(id).unwrap();
    assert_eq!(imported.preset_id, None);
    let copy = imported.folder_context.unwrap();
    assert!(copy.folder_name.starts_with("Client X nnn"));
    assert!(
        copy.folder_name.chars().count() <= 52,
        "{}",
        copy.folder_name
    );
    assert_eq!(copy.instructions.as_deref(), Some("Be formal.\nAlways."));
}
