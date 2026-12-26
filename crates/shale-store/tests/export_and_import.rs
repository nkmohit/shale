#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use serde_json::json;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationTree, Message,
    MessageStatus, ProviderKind, Role, TokenUsage, ToolCallRecord,
};
use shale_store::export::parse_conversation_json;
use shale_store::import_chatgpt::import_chatgpt_export_with_progress;
use shale_store::{
    ImportOptions, MemorySecretStore, Store, StoreError, export_conversation_json,
    export_conversation_markdown, import_chatgpt_export, import_chatgpt_reader,
};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

#[test]
fn export_markdown_and_json_roundtrip_with_branches_and_metadata() {
    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 9, 30, 0).unwrap();
    let mut conv = Conversation::new("Export Test");
    conv.created_at = t0;
    conv.updated_at = t0 + Duration::minutes(5);
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let mut u1 = Message::user(conv_id, None, "Write hello world");
    u1.created_at = t0 + Duration::seconds(1);
    u1.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "spec.pdf".into(),
        mime_type: "application/pdf".into(),
        kind: AttachmentKind::File,
        size_bytes: 512,
        path: None,
        data_base64: Some("SECRETBASE64PAYLOADNOTINMARKDOWN".into()),
        blob_sha256: None,
    });
    let u1_id = tree.insert_message(u1).unwrap();

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "println!(\"hello\");",
        MessageStatus::Complete,
    );
    a1.created_at = t0 + Duration::seconds(2);
    tree.insert_message(a1).unwrap();

    let mut a2 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "fn main() { println!(\"Hello, world!\"); }",
        MessageStatus::Complete,
    );
    a2.created_at = t0 + Duration::seconds(3);
    a2.reasoning = Some("Keep it idiomatic.".into());
    a2.usage = Some(TokenUsage {
        input_tokens: 12,
        output_tokens: 24,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    tree.insert_message(a2).unwrap();

    let md = export_conversation_markdown(&tree);
    assert!(md.contains("# Export Test"));
    assert!(md.contains("claude-sonnet-4-20250514"));
    assert!(md.contains("branch 2 of 2"));
    assert!(md.contains("**Branches:**"));
    assert!(md.contains("<summary>Reasoning</summary>"));
    assert!(md.contains("Keep it idiomatic."));
    assert!(md.contains("_Attachments: spec.pdf_"));
    assert!(!md.contains("SECRETBASE64PAYLOADNOTINMARKDOWN"));
    assert!(md.contains("_Tokens: 12 in / 24 out_"));

    let json_str = export_conversation_json(&tree).unwrap();
    let parsed = parse_conversation_json(&json_str).unwrap();
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed.conversation().id, conv_id);
    assert_eq!(parsed.current_active_path().len(), 2);

    // Reject unknown format / future version
    assert!(matches!(
        parse_conversation_json(
            r#"{"format":"other","version":1,"conversation":{},"messages":[]}"#
        ),
        Err(StoreError::Json(_)) | Err(StoreError::Import(_))
    ));
}

/// A conversation as older versions saved it, with local paths and secret URLs,
/// and its message as it may be exported or imported.
fn tree_with_old_attachment_sources() -> (ConversationTree, Message) {
    let conv = Conversation::new("Attachment paths");
    let mut message = Message::user(conv.id, None, "See attached");
    // (name, path) before and after redaction.
    let cases = [
        (("a.pdf", Some("/Users/alice/a.pdf")), ("a.pdf", None)),
        (("b.pdf", Some("C:\\Users\\alice\\b.pdf")), ("b.pdf", None)),
        (("c.pdf", Some("\\\\server\\alice\\c.pdf")), ("c.pdf", None)),
        (("d.pdf", Some("file:///home/alice/d.pdf")), ("d.pdf", None)),
        (
            (
                "example.com/doc",
                Some("HTTPS://alice:pw@example.com:8443/doc?X-Amz-Signature=s3cr3t#token=fr4g"),
            ),
            ("example.com/…", Some("https://example.com:8443")),
        ),
        (
            (
                "files.example.com/s/s3cr3t/a.txt",
                Some("https://files.example.com/s/s3cr3t/a.txt"),
            ),
            ("files.example.com/…", Some("https://files.example.com")),
        ),
        (
            ("example.com", Some("https://example.com/")),
            ("example.com", Some("https://example.com")),
        ),
        (("notes/e.md", None), ("notes/e.md", None)),
    ];
    let mut expected = message.clone();
    for ((name, path), (safe_name, safe_path)) in cases {
        let attachment = Attachment {
            id: AttachmentId::new(),
            name: name.into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::File,
            size_bytes: 4,
            path: path.map(str::to_owned),
            data_base64: Some("Qm9keQ==".into()),
            blob_sha256: None,
        };
        expected.attachments.push(Attachment {
            name: safe_name.into(),
            path: safe_path.map(str::to_owned),
            ..attachment.clone()
        });
        message.attachments.push(attachment);
    }
    let mut tree = ConversationTree::new(conv);
    tree.insert_message(message).unwrap();
    (tree, expected)
}

#[test]
fn exports_leave_out_local_attachment_paths_and_url_secrets() {
    let (tree, expected) = tree_with_old_attachment_sources();

    let json = export_conversation_json(&tree).unwrap();
    let markdown = export_conversation_markdown(&tree);
    for leaked in ["alice", "s3cr3t", "fr4g"] {
        assert!(!json.contains(leaked), "{leaked} in {json}");
        assert!(!markdown.contains(leaked), "{leaked} in {markdown}");
    }

    // Everything except the sources survives, and a second trip changes nothing.
    let parsed = parse_conversation_json(&json).unwrap();
    assert_eq!(parsed.get(expected.id), Some(&expected));
    assert_eq!(export_conversation_json(&parsed).unwrap(), json);
}

#[test]
fn json_export_leaves_out_the_search_service_of_a_tool_call() {
    let conv = Conversation::new("Web search");
    let mut message = Message::user(conv.id, None, "Search");
    let mut call = ToolCallRecord::pending("shale_web", "web_search", json!({"query": "news"}));
    call.destination = Some("SearXNG (search.home.example)".into());
    message.tool_calls.push(call);
    let id = message.id;
    let tree = ConversationTree::from_messages(conv, vec![message]).unwrap();

    let json = export_conversation_json(&tree).unwrap();
    assert!(!json.contains("search.home.example"), "{json}");
    let parsed = parse_conversation_json(&json).unwrap();
    let call = &parsed.get(id).unwrap().tool_calls[0];
    assert_eq!(call.arguments, json!({"query": "news"}));
}

#[test]
fn importing_an_old_json_export_drops_local_attachment_paths_and_url_secrets() {
    let (tree, expected) = tree_with_old_attachment_sources();
    // Older versions wrote messages without redacting them.
    let old_export = json!({
        "format": "shale.conversation",
        "version": 1,
        "conversation": tree.conversation(),
        "messages": tree.all_messages().collect::<Vec<_>>(),
    })
    .to_string();
    assert!(old_export.contains("/Users/alice/a.pdf"));

    let store = mem_store();
    let report = store
        .import_auto(old_export.as_str(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.messages_imported, 1);
    let stored = store.get_message(expected.id.to_foreign()).unwrap();
    assert_eq!(stored.attachments, expected.attachments);

    // The same holds for messages added to a conversation that is already stored.
    let store = mem_store();
    store.create_conversation(tree.conversation()).unwrap();
    let report = store
        .import_auto(old_export.as_str(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.messages_merged, 1);
    let stored = store.get_message(expected.id.to_foreign()).unwrap();
    assert_eq!(stored.attachments, expected.attachments);
}

fn chatgpt_msg(
    id: &str,
    role: &str,
    text: &str,
    time: Option<f64>,
    model: Option<&str>,
) -> serde_json::Value {
    let mut meta = serde_json::Map::new();
    if let Some(m) = model {
        meta.insert("model_slug".into(), json!(m));
    }
    json!({
        "id": id,
        "author": { "role": role },
        "create_time": time,
        "recipient": "all",
        "status": "finished_successfully",
        "content": { "content_type": "text", "parts": [text] },
        "metadata": meta
    })
}

#[test]
fn chatgpt_import_linear_edited_branch_regen_hidden_tool_chain_and_edge_cases() {
    let store = mem_store();

    // (a) Linear chat + (d) hidden system root + null root + attachments + (g) citation markers
    let conv_a = json!({
        "conversation_id": "11111111-1111-4111-8111-111111111111",
        "title": "Linear & Citations",
        "create_time": 1700000000.0,
        "update_time": 1700000050.5,
        "default_model_slug": "gpt-4o",
        "current_node": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2",
        "mapping": {
            "client-created-root": {
                "id": "client-created-root",
                "parent": null,
                "children": ["sys-hidden"],
                "message": null
            },
            "sys-hidden": {
                "id": "sys-hidden",
                "parent": "client-created-root",
                "children": ["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1"],
                "message": {
                    "id": "sys-hidden",
                    "author": { "role": "system" },
                    "create_time": 1700000000.0,
                    "content": { "content_type": "text", "parts": ["Hidden prompt"] },
                    "metadata": { "is_visually_hidden_from_conversation": true }
                }
            },
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1": {
                "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1",
                "parent": "sys-hidden",
                "children": ["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2"],
                "message": {
                    "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1",
                    "author": { "role": "user" },
                    "create_time": 1700000001.25,
                    "content": {
                        "content_type": "multimodal_text",
                        "parts": [
                            "Check this photo",
                            { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-1" }
                        ]
                    },
                    "metadata": {
                        "attachments": [
                            { "id": "f1", "name": "photo.jpg", "mime_type": "image/jpeg", "size": 2048 }
                        ]
                    }
                }
            },
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2": {
                "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2",
                "parent": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1",
                "children": [],
                "message": chatgpt_msg(
                    "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2",
                    "assistant",
                    "Looks great \u{E200}cite\u{E202}turn0search0\u{E201}!\u{E205}",
                    Some(1700000002.5),
                    None
                )
            }
        }
    });

    // (b) Edited prompt branch (2 root user siblings) + (c) regenerated assistant (3 siblings with equal/out-of-order times!)
    let conv_bc = json!({
        "id": "22222222-2222-4222-8222-222222222222",
        "title": "   ",
        "create_time": 1700001000.0,
        "update_time": 1700001020.0,
        "current_node": "asst-2b",
        "mapping": {
            "root": { "id": "root", "parent": null, "children": ["user-1", "user-2"], "message": null },
            "user-1": {
                "id": "user-1",
                "parent": "root",
                "children": ["asst-1"],
                "message": chatgpt_msg("user-1", "user", "First draft prompt", Some(1700001005.0), None)
            },
            "asst-1": {
                "id": "asst-1",
                "parent": "user-1",
                "children": [],
                "message": chatgpt_msg("asst-1", "assistant", "First reply", Some(1700001006.0), Some("gpt-4o"))
            },
            "user-2": {
                "id": "user-2",
                "parent": "root",
                "children": ["asst-2a", "asst-2b", "asst-2c"],
                "message": chatgpt_msg("user-2", "user", "Edited second prompt", Some(1700001002.0), None)
            },
            "asst-2a": {
                "id": "asst-2a",
                "parent": "user-2",
                "children": [],
                "message": chatgpt_msg("asst-2a", "assistant", "Regen 1", Some(1700001010.0), Some("gpt-4o"))
            },
            "asst-2b": {
                "id": "asst-2b",
                "parent": "user-2",
                "children": [],
                "message": chatgpt_msg("asst-2b", "assistant", "Regen 2", Some(1700001010.0), Some("gpt-4o"))
            },
            "asst-2c": {
                "id": "asst-2c",
                "parent": "user-2",
                "children": [],
                "message": chatgpt_msg("asst-2c", "assistant", "Regen 3", Some(1700001008.0), Some("gpt-4o"))
            }
        }
    });

    // (e) Collapsed tool chain + thoughts reasoning + (f) null timestamps + (h) non-UUID ids
    let conv_efh = json!({
        "id": "non-uuid-chatgpt-id-42",
        "title": "Tool Chain & Null Times",
        "create_time": null,
        "update_time": null,
        "current_node": "final-asst",
        "mapping": {
            "n-root": { "id": "n-root", "parent": null, "children": ["u1"], "message": null },
            "u1": {
                "id": "u1",
                "parent": "n-root",
                "children": ["a1"],
                "message": chatgpt_msg("u1", "user", "Compute 2+2", None, None)
            },
            "a1": {
                "id": "a1",
                "parent": "u1",
                "children": ["code-py"],
                "message": chatgpt_msg("a1", "assistant", "Running python...", None, Some("o3"))
            },
            "code-py": {
                "id": "code-py",
                "parent": "a1",
                "children": ["tool-out"],
                "message": {
                    "id": "code-py",
                    "author": { "role": "assistant" },
                    "create_time": null,
                    "recipient": "python",
                    "content": { "content_type": "code", "language": "python", "text": "print(2+2)" },
                    "metadata": {}
                }
            },
            "tool-out": {
                "id": "tool-out",
                "parent": "code-py",
                "children": ["thought-node"],
                "message": {
                    "id": "tool-out",
                    "author": { "role": "tool" },
                    "create_time": null,
                    "content": { "content_type": "execution_output", "text": "4" },
                    "metadata": {}
                }
            },
            "thought-node": {
                "id": "thought-node",
                "parent": "tool-out",
                "children": ["final-asst"],
                "message": {
                    "id": "thought-node",
                    "author": { "role": "assistant" },
                    "create_time": null,
                    "content": {
                        "content_type": "thoughts",
                        "thoughts": [{ "summary": "Verified 2+2=4", "content": "details" }]
                    },
                    "metadata": {}
                }
            },
            "final-asst": {
                "id": "final-asst",
                "parent": "thought-node",
                "children": [],
                "message": chatgpt_msg("final-asst", "assistant", "The answer is 4.", None, Some("o3"))
            }
        }
    });

    // (i) Corrupted parent pointing nowhere -> treated as root, imports cleanly!
    let conv_i = json!({
        "id": "33333333-3333-4333-8333-333333333333",
        "title": "Dangling Parent",
        "create_time": 1700002000.0,
        "mapping": {
            "orphan": {
                "id": "orphan",
                "parent": "nonexistent-parent-node",
                "children": ["reply"],
                "message": chatgpt_msg("orphan", "user", "Hello from orphan", Some(1700002001.0), None)
            },
            "reply": {
                "id": "reply",
                "parent": "orphan",
                "children": [],
                "message": chatgpt_msg("reply", "assistant", "Still works!", Some(1700002002.0), Some("gpt-4o"))
            }
        }
    });

    // Invalid: cyclic kept nodes, empty conversation, and malformed JSON element
    let conv_cycle = json!({
        "id": "44444444-4444-4444-8444-444444444444",
        "title": "Cycle",
        "mapping": {
            "x": { "id": "x", "parent": "y", "children": ["y"], "message": chatgpt_msg("x", "user", "a", Some(1.0), None) },
            "y": { "id": "y", "parent": "x", "children": ["x"], "message": chatgpt_msg("y", "assistant", "b", Some(2.0), None) }
        }
    });
    let conv_empty = json!({
        "id": "55555555-5555-4555-8555-555555555555",
        "title": "Empty",
        "mapping": { "root": { "id": "root", "parent": null, "children": [], "message": null } }
    });
    let malformed = json!("not-an-object");

    let payload = serde_json::to_vec(&json!([
        conv_a, conv_bc, conv_efh, conv_i, conv_cycle, conv_empty, malformed
    ]))
    .unwrap();

    let report = import_chatgpt_reader(&store, payload.as_slice()).unwrap();
    assert_eq!(report.imported_conversations, 4);
    assert_eq!(report.imported_messages, 2 + 6 + 3 + 2);
    assert_eq!(report.skipped_existing, 0);
    assert_eq!(report.skipped_invalid, 3);
    assert_eq!(
        report.summary(),
        "Imported 4 conversations (13 messages), skipped 3"
    );

    // Check (a)/(d)/(g)
    let id_a = "11111111-1111-4111-8111-111111111111".parse().unwrap();
    let tree_a = store.load_tree(id_a).unwrap();
    let path_a = tree_a.current_active_path();
    assert_eq!(path_a.len(), 2);
    assert!(path_a[0].content.contains("*[image omitted]*"));
    assert_eq!(path_a[0].attachments.len(), 1);
    assert_eq!(path_a[0].attachments[0].kind, AttachmentKind::Image);
    assert_eq!(path_a[1].content, "Looks great !");
    assert_eq!(path_a[1].model_id.as_deref(), Some("gpt-4o"));
    assert_eq!(path_a[1].provider_id, Some(ProviderKind::OpenAi));

    // Check (b)/(c): branch order & fallback title from whitespace-only title
    let id_bc = "22222222-2222-4222-8222-222222222222".parse().unwrap();
    let mut tree_bc = store.load_tree(id_bc).unwrap();
    assert_eq!(tree_bc.conversation().title, "First draft prompt");
    let path_bc = tree_bc.current_active_path();
    assert_eq!(path_bc.len(), 2);
    assert_eq!(path_bc[0].content, "Edited second prompt");
    assert_eq!(path_bc[1].content, "Regen 2");

    // Verify exact sibling order: user-1 then user-2, and Regen 1, Regen 2, Regen 3!
    let (u_idx, u_total, _) = tree_bc.siblings(path_bc[0].id);
    assert_eq!((u_idx, u_total), (1, 2));
    let (a_idx, a_total, a_sibs) = tree_bc.siblings(path_bc[1].id);
    assert_eq!((a_idx, a_total), (1, 3));
    let sib_texts: Vec<&str> = a_sibs
        .iter()
        .map(|id| tree_bc.get(*id).unwrap().content.as_str())
        .collect();
    assert_eq!(sib_texts, vec!["Regen 1", "Regen 2", "Regen 3"]);

    // Switching sibling works in O(depth).
    let prev = tree_bc.switch_sibling(path_bc[1].id, -1).unwrap();
    assert_eq!(tree_bc.get(prev).unwrap().content, "Regen 1");

    // Check (e)/(f)/(h): collapsed tool chain assistant -> assistant + reasoning folded
    let summaries = store.list_conversations().unwrap();
    let efh_summary = summaries
        .iter()
        .find(|s| s.title == "Tool Chain & Null Times")
        .unwrap();
    let tree_efh = store.load_tree(efh_summary.id).unwrap();
    let path_efh = tree_efh.current_active_path();
    assert_eq!(path_efh.len(), 3);
    assert_eq!(path_efh[0].role, Role::User);
    assert_eq!(path_efh[1].role, Role::Assistant);
    assert_eq!(path_efh[1].content, "Running python...");
    assert_eq!(path_efh[2].role, Role::Assistant);
    assert_eq!(path_efh[2].content, "The answer is 4.");
    assert_eq!(
        path_efh[2].reasoning.as_deref(),
        Some("Verified 2+2=4\ndetails")
    );

    // Check (i): dangling parent imported cleanly
    let id_i = "33333333-3333-4333-8333-333333333333".parse().unwrap();
    let tree_i = store.load_tree(id_i).unwrap();
    assert_eq!(tree_i.len(), 2);

    // Idempotent re-import: rename a conversation locally, re-import, verify skipped & not overwritten!
    store.rename_conversation(id_a, "My Local Rename").unwrap();
    let second = import_chatgpt_reader(&store, payload.as_slice()).unwrap();
    assert_eq!(second.imported_conversations, 0);
    assert_eq!(second.skipped_existing, 4);
    assert_eq!(second.skipped_invalid, 3);
    assert_eq!(
        store.get_conversation(id_a).unwrap().title,
        "My Local Rename"
    );
}

#[test]
fn chatgpt_import_sharded_directory_duplicate_node_uuids_and_zip_rejection() {
    let dir = tempdir().unwrap();
    let store = mem_store();

    // Two shards sharing the same node UUID across different conversations!
    let shared_node_uuid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let shard0 = json!([{
        "conversation_id": "66666666-6666-4666-8666-666666666666",
        "title": "Shard Zero",
        "create_time": 1700003000.0,
        "mapping": {
            shared_node_uuid: {
                "id": shared_node_uuid,
                "parent": null,
                "children": [],
                "message": chatgpt_msg(shared_node_uuid, "user", "From shard 0", Some(1700003001.0), None)
            }
        }
    }]);
    let shard1 = json!([{
        "conversation_id": "77777777-7777-4777-8777-777777777777",
        "title": "Shard One",
        "create_time": 1700004000.0,
        "mapping": {
            shared_node_uuid: {
                "id": shared_node_uuid,
                "parent": null,
                "children": [],
                "message": chatgpt_msg(shared_node_uuid, "user", "From shard 1", Some(1700004001.0), None)
            }
        }
    }]);

    std::fs::write(
        dir.path().join("conversations-000.json"),
        serde_json::to_vec(&shard0).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("conversations-001.json"),
        serde_json::to_vec(&shard1).unwrap(),
    )
    .unwrap();

    let mut progress_calls = 0usize;
    let report = import_chatgpt_export_with_progress(&store, dir.path(), |_| {
        progress_calls += 1;
    })
    .unwrap();
    assert_eq!(report.imported_conversations, 2);
    assert_eq!(report.imported_messages, 2);
    assert!(progress_calls >= 1);

    // Zip file returns helpful Import error.
    let zip_path = dir.path().join("export.zip");
    std::fs::write(&zip_path, b"PK\x03\x04").unwrap();
    let err = import_chatgpt_export(&store, &zip_path).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("unzip")));
}

#[test]
fn chatgpt_import_preserves_attachment_only_messages() {
    let store = mem_store();

    let conv = json!({
        "conversation_id": "88888888-8888-4888-8888-888888888881",
        "title": "Attachment Only",
        "create_time": 1700010000.0,
        "current_node": "a2",
        "mapping": {
            "root": { "id": "root", "parent": null, "children": ["u1"], "message": null },
            "u1": {
                "id": "u1",
                "parent": "root",
                "children": ["a1"],
                "message": {
                    "id": "u1",
                    "author": { "role": "user" },
                    "create_time": 1700010001.0,
                    "content": { "content_type": "text", "parts": [""] },
                    "metadata": {
                        "attachments": [
                            { "name": "spec.pdf", "mime_type": "application/pdf", "size": 1024 }
                        ]
                    }
                }
            },
            "a1": {
                "id": "a1",
                "parent": "u1",
                "children": ["u2"],
                "message": chatgpt_msg("a1", "assistant", "I see spec.pdf.", Some(1700010002.0), Some("gpt-4o"))
            },
            "u2": {
                "id": "u2",
                "parent": "a1",
                "children": ["empty-no-attach"],
                "message": {
                    "id": "u2",
                    "author": { "role": "user" },
                    "create_time": 1700010003.0,
                    "content": { "content_type": "multimodal_text", "parts": [] },
                    "metadata": {
                        "attachments": [
                            { "name": "diagram.png", "mime_type": "image/png", "size_bytes": 4096 },
                            { "name": "notes.txt", "mime_type": "text/plain", "size": 256 }
                        ]
                    }
                }
            },
            "empty-no-attach": {
                "id": "empty-no-attach",
                "parent": "u2",
                "children": ["a2"],
                "message": {
                    "id": "empty-no-attach",
                    "author": { "role": "user" },
                    "create_time": 1700010004.0,
                    "content": { "content_type": "text", "parts": ["   "] },
                    "metadata": {}
                }
            },
            "a2": {
                "id": "a2",
                "parent": "empty-no-attach",
                "children": [],
                "message": chatgpt_msg("a2", "assistant", "Got both files.", Some(1700010005.0), Some("gpt-4o"))
            }
        }
    });

    let payload = serde_json::to_vec(&json!([conv])).unwrap();
    let report = import_chatgpt_reader(&store, payload.as_slice()).unwrap();
    assert_eq!(report.imported_conversations, 1);
    assert_eq!(report.imported_messages, 4);

    let conv_id = "88888888-8888-4888-8888-888888888881".parse().unwrap();
    let tree = store.load_tree(conv_id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 4);

    assert_eq!(path[0].role, Role::User);
    assert_eq!(path[0].content, "*[attachment: spec.pdf]*");
    assert_eq!(path[0].attachments.len(), 1);
    assert_eq!(path[0].attachments[0].name, "spec.pdf");
    assert_eq!(path[0].attachments[0].mime_type, "application/pdf");
    assert_eq!(path[0].attachments[0].kind, AttachmentKind::File);
    assert_eq!(path[0].attachments[0].size_bytes, 1024);

    assert_eq!(path[2].role, Role::User);
    assert_eq!(path[2].content, "*[attachments: diagram.png, notes.txt]*");
    assert_eq!(path[2].attachments.len(), 2);
    assert_eq!(path[2].attachments[0].kind, AttachmentKind::Image);
    assert_eq!(path[2].attachments[0].size_bytes, 4096);
    assert_eq!(path[2].attachments[1].kind, AttachmentKind::File);
    assert_eq!(path[2].attachments[1].size_bytes, 256);

    // Searchable via FTS5 after reader import.
    let (hits, _) = store.search_messages("spec.pdf", 10).unwrap();
    assert!(!hits.is_empty());
}

#[test]
fn chatgpt_import_preserves_reasoning_thought_bodies_and_recap() {
    let store = mem_store();

    let conv = json!({
        "conversation_id": "88888888-8888-4888-8888-888888888882",
        "title": "Reasoning Models",
        "create_time": 1700020000.0,
        "current_node": "a2",
        "mapping": {
            "root": { "id": "root", "parent": null, "children": ["u1"], "message": null },
            "u1": {
                "id": "u1",
                "parent": "root",
                "children": ["t1"],
                "message": chatgpt_msg("u1", "user", "Solve the puzzle", Some(1700020001.0), None)
            },
            "t1": {
                "id": "t1",
                "parent": "u1",
                "children": ["recap1"],
                "message": {
                    "id": "t1",
                    "author": { "role": "assistant" },
                    "create_time": 1700020002.0,
                    "content": {
                        "content_type": "thoughts",
                        "thoughts": [
                            { "summary": "Plan", "content": "Detailed chain of thought \u{E200}cite\u{E201}step 1" },
                            { "summary": "", "content": "Body without summary" },
                            { "content": "Body with omitted summary" },
                            { "summary": "Identical", "content": "Identical" }
                        ]
                    },
                    "metadata": {}
                }
            },
            "recap1": {
                "id": "recap1",
                "parent": "t1",
                "children": ["a1"],
                "message": {
                    "id": "recap1",
                    "author": { "role": "assistant" },
                    "create_time": 1700020003.0,
                    "content": {
                        "content_type": "reasoning_recap",
                        "content": "Thought for 12 seconds"
                    },
                    "metadata": {}
                }
            },
            "a1": {
                "id": "a1",
                "parent": "recap1",
                "children": ["u2"],
                "message": chatgpt_msg("a1", "assistant", "Final answer.", Some(1700020004.0), Some("o3"))
            },
            "u2": {
                "id": "u2",
                "parent": "a1",
                "children": ["t2"],
                "message": chatgpt_msg("u2", "user", "Double check", Some(1700020005.0), None)
            },
            "t2": {
                "id": "t2",
                "parent": "u2",
                "children": ["a2"],
                "message": {
                    "id": "t2",
                    "author": { "role": "assistant" },
                    "create_time": 1700020006.0,
                    "content": {
                        "content_type": "thoughts",
                        "thoughts": [
                            { "content": "Only content body present" }
                        ]
                    },
                    "metadata": {}
                }
            },
            "a2": {
                "id": "a2",
                "parent": "t2",
                "children": [],
                "message": chatgpt_msg("a2", "assistant", "Confirmed.", Some(1700020007.0), Some("o4-mini"))
            }
        }
    });

    let payload = serde_json::to_vec(&json!([conv])).unwrap();
    let report = import_chatgpt_reader(&store, payload.as_slice()).unwrap();
    assert_eq!(report.imported_conversations, 1);
    assert_eq!(report.imported_messages, 4);

    let conv_id = "88888888-8888-4888-8888-888888888882".parse().unwrap();
    let tree = store.load_tree(conv_id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 4);

    assert_eq!(
        path[1].reasoning.as_deref(),
        Some(
            "Plan\nDetailed chain of thought step 1\n\n\
             Body without summary\n\n\
             Body with omitted summary\n\n\
             Identical\n\n\
             Thought for 12 seconds"
        )
    );
    assert_eq!(
        path[3].reasoning.as_deref(),
        Some("Only content body present")
    );
}

#[test]
fn chatgpt_import_preserves_voice_and_structured_parts() {
    let store = mem_store();

    let conv = json!({
        "conversation_id": "88888888-8888-4888-8888-888888888883",
        "title": "Voice & Structured Parts",
        "create_time": 1700030000.0,
        "current_node": "a3",
        "mapping": {
            "root": { "id": "root", "parent": null, "children": ["u1"], "message": null },
            "u1": {
                "id": "u1",
                "parent": "root",
                "children": ["a1"],
                "message": {
                    "id": "u1",
                    "author": { "role": "user" },
                    "create_time": 1700030001.0,
                    "content": {
                        "content_type": "multimodal_text",
                        "parts": [
                            { "content_type": "audio_asset_pointer", "asset_pointer": "file-service://audio-1" },
                            { "content_type": "audio_transcription", "text": "Hello from voice mode" }
                        ]
                    },
                    "metadata": {}
                }
            },
            "a1": {
                "id": "a1",
                "parent": "u1",
                "children": ["u2"],
                "message": {
                    "id": "a1",
                    "author": { "role": "assistant" },
                    "create_time": 1700030002.0,
                    "recipient": "all",
                    "content": {
                        "content_type": "multimodal_text",
                        "parts": [
                            { "content_type": "text", "text": "Here is what I found:" },
                            {
                                "content_type": "tether_quote",
                                "title": "Rust Book",
                                "url": "https://doc.rust-lang.org/book/",
                                "text": "Ownership is Rust's most unique feature."
                            },
                            { "content_type": "code", "language": "rust", "text": "fn main() {}" },
                            { "content_type": "execution_output", "text": "ok" }
                        ]
                    },
                    "metadata": { "model_slug": "gpt-4o" }
                }
            },
            "u2": {
                "id": "u2",
                "parent": "a1",
                "children": ["a2"],
                "message": {
                    "id": "u2",
                    "author": { "role": "user" },
                    "create_time": 1700030003.0,
                    "content": {
                        "content_type": "tether_quote",
                        "title": "RFC",
                        "text": "Quoted requirement"
                    },
                    "metadata": {}
                }
            },
            "a2": {
                "id": "a2",
                "parent": "u2",
                "children": ["a3"],
                "message": {
                    "id": "a2",
                    "author": { "role": "assistant" },
                    "create_time": 1700030004.0,
                    "recipient": "all",
                    "content": {
                        "content_type": "code",
                        "language": "python",
                        "text": "print(42)"
                    },
                    "metadata": { "model_slug": "gpt-4o" }
                }
            },
            "a3": {
                "id": "a3",
                "parent": "a2",
                "children": [],
                "message": {
                    "id": "a3",
                    "author": { "role": "assistant" },
                    "create_time": 1700030005.0,
                    "recipient": "all",
                    "content": {
                        "content_type": "execution_output",
                        "text": "42"
                    },
                    "metadata": { "model_slug": "gpt-4o" }
                }
            }
        }
    });

    let payload = serde_json::to_vec(&json!([conv])).unwrap();
    let report = import_chatgpt_reader(&store, payload.as_slice()).unwrap();
    assert_eq!(report.imported_conversations, 1);
    assert_eq!(report.imported_messages, 5);

    let conv_id = "88888888-8888-4888-8888-888888888883".parse().unwrap();
    let tree = store.load_tree(conv_id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 5);

    assert_eq!(path[0].role, Role::User);
    assert_eq!(path[0].content, "Hello from voice mode");

    assert_eq!(path[1].role, Role::Assistant);
    assert!(path[1].content.contains("Here is what I found:"));
    assert!(path[1].content.contains(
        "> Ownership is Rust's most unique feature.\n— [Rust Book](https://doc.rust-lang.org/book/)"
    ));
    assert!(path[1].content.contains("```rust\nfn main() {}\n```"));
    assert!(path[1].content.contains("```\nok\n```"));

    assert_eq!(path[2].role, Role::User);
    assert_eq!(path[2].content, "> Quoted requirement\n— RFC");

    assert_eq!(path[3].role, Role::Assistant);
    assert_eq!(path[3].content, "```python\nprint(42)\n```");

    assert_eq!(path[4].role, Role::Assistant);
    assert_eq!(path[4].content, "```\n42\n```");

    // Verify FTS5 search finds both the conversation title and imported voice transcript.
    let (hits, _) = store.search_messages("voice", 10).unwrap();
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|h| h.conversation_id == conv_id));
    assert_eq!(hits[0].source, shale_core::SearchHitSource::Title);
    assert_eq!(hits[1].source, shale_core::SearchHitSource::Content);
}

#[test]
fn chatgpt_import_cancellable_stops_between_conversations_and_reports_partial_progress() {
    use shale_store::import_chatgpt::import_chatgpt_export_with_progress_cancellable;
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = mem_store();
    let dir = tempfile::tempdir().unwrap();

    let mut items = Vec::with_capacity(60);
    for i in 0..60 {
        let cid = format!("conv-cancel-{i:03}");
        let uid = format!("u-{i:03}");
        let aid = format!("a-{i:03}");
        items.push(json!({
            "id": cid,
            "title": format!("Cancelable #{i}"),
            "create_time": 1700000000.0 + i as f64,
            "current_node": aid,
            "mapping": {
                uid.clone(): {
                    "id": uid,
                    "parent": null,
                    "children": [aid],
                    "message": chatgpt_msg(&uid, "user", &format!("Prompt {i}"), Some(1700000001.0), None)
                },
                aid.clone(): {
                    "id": aid,
                    "parent": uid,
                    "children": [],
                    "message": chatgpt_msg(&aid, "assistant", &format!("Reply {i}"), Some(1700000002.0), Some("gpt-4o"))
                }
            }
        }));
    }
    let path = dir.path().join("conversations.json");
    std::fs::write(&path, serde_json::to_vec(&items).unwrap()).unwrap();

    // 1. Pre-cancelled flag imports zero conversations.
    let already_cancelled = AtomicBool::new(true);
    let pre_report =
        import_chatgpt_export_with_progress_cancellable(&store, &path, &already_cancelled, |_| {})
            .unwrap();
    assert!(pre_report.cancelled);
    assert_eq!(pre_report.imported_conversations, 0);
    assert!(store.list_conversations().unwrap().is_empty());

    // 2. Cancelling from the progress callback (fires after 25 conversations)
    //    stops before importing all 60 and keeps committed transactions consistent.
    let cancel = AtomicBool::new(false);
    let report =
        import_chatgpt_export_with_progress_cancellable(&store, &path, &cancel, |partial| {
            if partial.imported_conversations >= 25 {
                cancel.store(true, Ordering::Release);
            }
        })
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.imported_conversations, 25);
    assert_eq!(report.imported_messages, 50);
    assert_eq!(store.list_conversations().unwrap().len(), 25);
}
