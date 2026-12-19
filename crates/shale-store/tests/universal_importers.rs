use std::io::Cursor;
use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use serde_json::json;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationTree, Folder, Message,
    MessageStatus, ProviderKind, Role, TokenUsage, ToolCallRecord,
};
use shale_store::importers::ImportReport as UniversalReport;
use shale_store::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportSourceFormat, MemorySecretStore,
    SNIPPET_CLOSE, SNIPPET_OPEN, Store, StoreError, detect_import_format, export_conversation_json,
    export_conversation_markdown, import_auto_file, import_chatgpt_export,
};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

fn claude_sample() -> String {
    serde_json::to_string_pretty(&json!([
        {
            "uuid": "c1111111-1111-4111-8111-111111111111",
            "name": "Rust Ownership Deep Dive",
            "created_at": "2025-05-01T10:00:00.000000Z",
            "updated_at": "2025-05-01T10:05:00.000000Z",
            "chat_messages": [
                {
                    "uuid": "m1111111-1111-4111-8111-111111111111",
                    "text": "Explain Pin and Unpin in Rust",
                    "content": [
                        { "type": "text", "text": "Explain Pin and Unpin in Rust" }
                    ],
                    "sender": "human",
                    "created_at": "2025-05-01T10:00:01Z",
                    "attachments": [
                        { "file_name": "pin_notes.md", "file_type": "text/markdown", "file_size": 1024 }
                    ],
                    "files": [
                        { "file_name": "memory_layout.png" }
                    ]
                },
                {
                    "uuid": "m2222222-2222-4222-8222-222222222222",
                    "text": "fallback ignored when content blocks exist",
                    "content": [
                        { "type": "thinking", "thinking": "Recall self-referential futures and structural pinning." },
                        { "type": "text", "text": "`Pin<P>` prevents moving a `!Unpin` value out of its memory address (quasar_claude_token)." }
                    ],
                    "sender": "assistant",
                    "model": "claude-sonnet-4-20250514",
                    "created_at": "2025-05-01T10:00:08Z"
                }
            ]
        },
        {
            "uuid": "c2222222-2222-4222-8222-222222222222",
            "name": "",
            "created_at": "2025-05-02T08:00:00Z",
            "chat_messages": [
                {
                    "uuid": "m3333333-3333-4333-8333-333333333333",
                    "text": "Fallback plain text question",
                    "content": [],
                    "sender": "human",
                    "created_at": "2025-05-02T08:00:01Z"
                },
                {
                    "uuid": "m4444444-4444-4444-8444-444444444444",
                    "text": "Plain text answer without content blocks.",
                    "sender": "assistant",
                    "created_at": "2025-05-02T08:00:04Z"
                }
            ]
        }
    ]))
    .unwrap()
}

fn chatgpt_sample() -> String {
    serde_json::to_string_pretty(&json!([
        {
            "conversation_id": "99999999-9999-4999-8999-999999999999",
            "title": "ChatGPT Auto Test",
            "create_time": 1700000000.0,
            "update_time": 1700000010.0,
            "default_model_slug": "gpt-4o",
            "current_node": "a2",
            "mapping": {
                "root": { "id": "root", "parent": null, "children": ["u1"], "message": null },
                "u1": {
                    "id": "u1",
                    "parent": "root",
                    "children": ["a1", "a2"],
                    "message": {
                        "author": { "role": "user" },
                        "create_time": 1700000001.0,
                        "content": { "content_type": "text", "parts": ["Compare B-trees and LSM trees"] }
                    }
                },
                "a1": {
                    "id": "a1",
                    "parent": "u1",
                    "children": [],
                    "message": {
                        "author": { "role": "assistant" },
                        "create_time": 1700000002.0,
                        "content": { "content_type": "text", "parts": ["First draft answer"] }
                    }
                },
                "a2": {
                    "id": "a2",
                    "parent": "u1",
                    "children": [],
                    "message": {
                        "author": { "role": "assistant" },
                        "create_time": 1700000003.0,
                        "content": { "content_type": "text", "parts": ["B-trees excel at reads; LSM trees optimize writes (quasar_chatgpt_token)."] }
                    }
                }
            }
        }
    ]))
    .unwrap()
}

fn cherry_indexeddb_sample() -> String {
    let assistants_state = json!({
        "assistants": [
            {
                "id": "asst-default",
                "topics": [
                    { "id": "topic-blocks", "name": "Recovered Title From LocalStorage" }
                ]
            }
        ]
    });
    let persist_root = json!({
        "assistants": assistants_state.to_string()
    });
    serde_json::to_string_pretty(&json!({
        "time": 1735689600000i64,
        "version": 5,
        "localStorage": {
            "persist:cherry-studio": persist_root.to_string()
        },
        "indexedDB": {
            "topics": [
                {
                    "id": "topic-blocks",
                    "messages": [
                        {
                            "id": "cm-1",
                            "role": "user",
                            "blocks": ["blk-u1"],
                            "createdAt": "2025-03-10T12:00:00Z"
                        },
                        {
                            "id": "cm-2",
                            "role": "assistant",
                            "blocks": ["blk-think", "blk-a1"],
                            "model": { "id": "gemini-2.5-pro", "provider": "google" },
                            "createdAt": "2025-03-10T12:00:05Z"
                        }
                    ]
                }
            ],
            "message_blocks": [
                { "id": "blk-u1", "messageId": "cm-1", "type": "main_text", "content": "How does SQLite FTS5 rank results?" },
                { "id": "blk-think", "messageId": "cm-2", "type": "thinking", "content": "FTS5 uses Okapi BM25 by default." },
                { "id": "blk-a1", "messageId": "cm-2", "type": "main_text", "content": "SQLite FTS5 ranks matches using BM25 scoring (quasar_cherry_token)." }
            ]
        }
    }))
    .unwrap()
}

fn chatbox_sample() -> String {
    serde_json::to_string_pretty(&json!({
        "settings": {
            "openaiKey": "sk-live-do-not-import-this-secret-value-9999"
        },
        "chat-sessions": [
            {
                "id": "cb-session-1",
                "name": "WAL Concurrency",
                "type": "chat",
                "messages": [
                    {
                        "id": "cb-m1",
                        "role": "system",
                        "content": "Answer concisely.",
                        "timestamp": 1735689600000i64
                    },
                    {
                        "id": "cb-m2",
                        "role": "user",
                        "content": "Can readers and a writer run concurrently in WAL mode?",
                        "timestamp": 1735689610000i64
                    },
                    {
                        "id": "cb-m3",
                        "role": "assistant",
                        "contentParts": [
                            { "type": "reasoning", "text": "Check SQLite WAL snapshot isolation." },
                            { "type": "text", "text": "Yes, WAL allows multiple concurrent readers alongside one writer (quasar_chatbox_token)." }
                        ],
                        "model": "openai/gpt-4.1",
                        "timestamp": 1735689620000i64
                    }
                ]
            },
            {
                "id": "cb-empty-session",
                "name": "Empty Welcome Tab",
                "messages": []
            }
        ]
    }))
    .unwrap()
}

fn open_webui_branching_sample() -> String {
    serde_json::to_string_pretty(&json!([
        {
            "id": "owui-conv-branch",
            "title": "Open WebUI Branching Tree",
            "created_at": 1735689600,
            "updated_at": 1735689700,
            "chat": {
                "id": "owui-conv-branch",
                "title": "Open WebUI Branching Tree",
                "models": ["gpt-4.1"],
                "history": {
                    "currentId": "ow-a2",
                    "messages": {
                        "ow-u1": {
                            "id": "ow-u1",
                            "parentId": null,
                            "childrenIds": ["ow-a1", "ow-a2", "ow-a3"],
                            "role": "user",
                            "content": "Give me three haiku variants.",
                            "timestamp": 1735689601
                        },
                        "ow-a1": {
                            "id": "ow-a1",
                            "parentId": "ow-u1",
                            "childrenIds": [],
                            "role": "assistant",
                            "content": "Variant one haiku",
                            "model": "gpt-4.1",
                            "timestamp": 1735689605
                        },
                        "ow-a2": {
                            "id": "ow-a2",
                            "parentId": "ow-u1",
                            "childrenIds": [],
                            "role": "assistant",
                            "content": "Variant two haiku (quasar_openwebui_token)",
                            "model": "claude-3-7-sonnet",
                            "reasoning": "Count 5-7-5 syllables carefully.",
                            "timestamp": 1735689602
                        },
                        "ow-a3": {
                            "id": "ow-a3",
                            "parentId": "ow-u1",
                            "childrenIds": [],
                            "role": "assistant",
                            "content": "Variant three haiku",
                            "model": "gpt-4.1",
                            "timestamp": 1735689603
                        }
                    }
                },
                "messages": [
                    { "id": "ow-u1", "role": "user", "content": "Give me three haiku variants." },
                    { "id": "ow-a2", "role": "assistant", "content": "Variant two haiku (quasar_openwebui_token)" }
                ]
            }
        }
    ]))
    .unwrap()
}

fn sample_shale_tree_and_json() -> (ConversationTree, String) {
    let t0 = Utc.with_ymd_and_hms(2026, 4, 15, 14, 0, 0).unwrap();
    let mut conv = Conversation::new("Shale Native Export");
    conv.created_at = t0;
    conv.updated_at = t0 + Duration::minutes(3);
    conv.pinned = true;
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let mut u1 = Message::user(conv_id, None, "Benchmark zero-copy parsing");
    u1.created_at = t0 + Duration::seconds(1);
    u1.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "trace.json".into(),
        mime_type: "application/json".into(),
        kind: AttachmentKind::File,
        size_bytes: 2048,
        path: None,
        data_base64: None,
    });
    let u1_id = tree.insert_message(u1).unwrap();

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "First branch result.",
        MessageStatus::Complete,
    );
    a1.created_at = t0 + Duration::seconds(2);
    tree.insert_message(a1).unwrap();

    let mut a2 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Zero-copy slicing avoids heap churn (quasar_shale_token).",
        MessageStatus::Complete,
    );
    a2.created_at = t0 + Duration::seconds(3);
    a2.reasoning = Some("Compare borrowed slices vs owned Strings.".into());
    a2.usage = Some(TokenUsage {
        input_tokens: 120,
        output_tokens: 80,
        reasoning_tokens: 30,
        cached_tokens: 40,
        cache_creation_tokens: 0,
    });
    a2.tool_calls.push(ToolCallRecord::pending(
        "fs",
        "read_file",
        json!({"path": "lib.rs"}),
    ));
    tree.insert_message(a2).unwrap();

    let exported = export_conversation_json(&tree).unwrap();
    (tree, exported)
}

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

    let loaded = dest_store.load_tree(tree.conversation().id).unwrap();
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
        let (hits, _) = store.search_messages(token, 10).unwrap();
        assert_eq!(hits.len(), 1, "expected 1 FTS5 hit for {token}");
        assert!(
            hits[0].snippet.contains(SNIPPET_OPEN)
                && hits[0].snippet.contains(token)
                && hits[0].snippet.contains(SNIPPET_CLOSE),
            "expected highlighted snippet for {token}, got {:?}",
            hits[0].snippet
        );
    }
}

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
fn reimporting_shale_json_does_not_double_count_usage_or_cost() {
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
    });
    a1.latency = Some(shale_core::ResponseLatency::from_metrics(140, 1_800, 110));
    tree.insert_message(a1).unwrap();
    source_store.save_tree(&tree).unwrap();

    let exported = export_conversation_json(&tree).unwrap();

    // 1. First import into a fresh destination store preserves usage and latency.
    let dest_store = mem_store();
    let first = dest_store
        .import_auto(exported.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(first.conversations_imported, 1);
    let summary_first = dest_store.compute_cost_summary().unwrap();
    assert_eq!(summary_first.total_requests, 1);
    assert_eq!(summary_first.total_usage.input_tokens, 1_000_000);
    assert!((summary_first.total_cost_usd - 2.5).abs() < 1e-9);

    // 2. Re-importing the same export with skip_existing=false remaps IDs and clears
    //    usage/latency so cost analytics never double-count.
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
        assert_eq!(summary_after.total_requests, 1);
        assert_eq!(summary_after.total_usage.input_tokens, 1_000_000);
        assert!((summary_after.total_cost_usd - 2.5).abs() < 1e-9);
    }

    // 3. Bulk array containing duplicate copies of the same conversation in a single
    //    transaction with skip_existing=false counts usage only once.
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
    assert_eq!(bulk_summary.total_requests, 1);
    assert_eq!(bulk_summary.total_usage.input_tokens, 1_000_000);
    assert!((bulk_summary.total_cost_usd - 2.5).abs() < 1e-9);

    // 4. Message-ID collision under a different conversation ID also remaps and clears
    //    usage/latency rather than double-counting.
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
    assert_eq!(after_collide.total_requests, 1);
    assert_eq!(after_collide.total_usage.input_tokens, 1_000_000);
    assert!((after_collide.total_cost_usd - 2.5).abs() < 1e-9);
}

#[test]
fn streaming_multi_megabyte_json_exports_import_with_exact_parity() {
    use std::io::{BufWriter, Write};

    let dir = tempdir().unwrap();
    // ~4 KiB deterministic payload per message so 150+ conversations exceed 2–4 MiB
    // and span multiple bounded transaction batches (batch size = 64 convs / 500 msgs).
    let filler = "The quick brown fox jumps over the lazy dog. ".repeat(90);
    assert!(filler.len() > 4000);

    // 1. Claude multi-megabyte export (150 conversations x 6 messages = 900 messages, >4 MiB)
    {
        let path = dir.path().join("claude_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        w.write_all(b"[").unwrap();
        let conv_count = 150usize;
        for c in 0..conv_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let mut msgs = Vec::with_capacity(6);
            for m in 0..6usize {
                let is_user = m % 2 == 0;
                let sentinel = format!("claude_scale_c{c}_m{m}");
                let blocks = if is_user {
                    json!([
                        { "type": "text", "text": format!("{sentinel} {filler}") }
                    ])
                } else {
                    json!([
                        { "type": "thinking", "thinking": format!("Reasoning for {sentinel}") },
                        { "type": "text", "text": format!("Reply {sentinel} {filler}") }
                    ])
                };
                msgs.push(json!({
                    "uuid": format!("claude-msg-{c}-{m}"),
                    "sender": if is_user { "human" } else { "assistant" },
                    "content": blocks,
                    "model": "claude-sonnet-4-20250514",
                    "created_at": format!("2025-05-01T{:02}:{:02}:{:02}Z", c / 60, c % 60, m)
                }));
            }
            serde_json::to_writer(
                &mut w,
                &json!({
                    "uuid": format!("claude-conv-{c}"),
                    "name": format!("Claude Scale Chat {c}"),
                    "created_at": "2025-05-01T00:00:00Z",
                    "chat_messages": msgs
                }),
            )
            .unwrap();
        }
        w.write_all(b"]").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 3 * 1024 * 1024,
            "expected >3 MiB Claude fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::Claude);
        assert_eq!(report.conversations_imported, conv_count as u64);
        assert_eq!(report.messages_imported, (conv_count * 6) as u64);
        assert_eq!(report.skipped, 0);

        let (first_hits, _) = store.search_messages("claude_scale_c0_m5", 5).unwrap();
        assert_eq!(first_hits.len(), 1);
        let (last_hits, _) = store.search_messages("claude_scale_c149_m5", 5).unwrap();
        assert_eq!(last_hits.len(), 1);

        let last_tree = store.load_tree(last_hits[0].conversation_id).unwrap();
        assert_eq!(last_tree.conversation().title, "Claude Scale Chat 149");
        let last_path = last_tree.current_active_path();
        assert_eq!(last_path.len(), 6);
        assert_eq!(
            last_path[5].reasoning.as_deref(),
            Some("Reasoning for claude_scale_c149_m5")
        );
        assert_eq!(last_path[5].provider_id, Some(ProviderKind::Anthropic));
    }

    // 2. Cherry Studio multi-megabyte IndexedDB export (150 topics x 4 messages, >2 MiB)
    {
        let path = dir.path().join("cherry_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let topic_count = 150usize;
        let ls_topics: Vec<_> = (0..topic_count)
            .map(|c| json!({ "id": format!("cherry-topic-{c}"), "name": format!("Cherry Topic {c}") }))
            .collect();
        let persist_root = json!({
            "assistants": json!({ "assistants": [{ "id": "a1", "topics": ls_topics }] }).to_string()
        });

        w.write_all(b"{\"version\":5,\"localStorage\":{\"persist:cherry-studio\":")
            .unwrap();
        serde_json::to_writer(&mut w, &persist_root.to_string()).unwrap();
        w.write_all(b"},\"indexedDB\":{\"unused_blobs\":{\"huge\":\"")
            .unwrap();
        w.write_all(&vec![b'x'; 128 * 1024]).unwrap();
        w.write_all(b"\"},\"topics\":[").unwrap();
        for c in 0..topic_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let msgs: Vec<_> = (0..4usize)
                .map(|m| {
                    json!({
                        "id": format!("ch-m-{c}-{m}"),
                        "role": if m % 2 == 0 { "user" } else { "assistant" },
                        "blocks": [format!("ch-blk-{c}-{m}")],
                        "model": { "id": "gemini-2.5-pro" },
                        "createdAt": 1735689600000i64 + (c as i64 * 10_000) + (m as i64 * 1000)
                    })
                })
                .collect();
            serde_json::to_writer(
                &mut w,
                &json!({ "id": format!("cherry-topic-{c}"), "messages": msgs }),
            )
            .unwrap();
        }
        w.write_all(b"],\"message_blocks\":[").unwrap();
        let mut first_blk = true;
        for c in 0..topic_count {
            for m in 0..4usize {
                if !first_blk {
                    w.write_all(b",").unwrap();
                }
                first_blk = false;
                serde_json::to_writer(
                    &mut w,
                    &json!({
                        "id": format!("ch-blk-{c}-{m}"),
                        "messageId": format!("ch-m-{c}-{m}"),
                        "type": "main_text",
                        "content": format!("cherry_scale_c{c}_m{m} {filler}")
                    }),
                )
                .unwrap();
            }
        }
        w.write_all(b"]}}").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Cherry Studio fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::CherryStudio);
        assert_eq!(report.conversations_imported, topic_count as u64);
        assert_eq!(report.messages_imported, (topic_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (hits, _) = store.search_messages("cherry_scale_c149_m3", 5).unwrap();
        assert_eq!(hits.len(), 1);
        let tree = store.load_tree(hits[0].conversation_id).unwrap();
        assert_eq!(tree.conversation().title, "Cherry Topic 149");
        assert_eq!(
            tree.current_active_path()[3].provider_id,
            Some(ProviderKind::Google)
        );
    }

    // 3. Chatbox multi-megabyte export with large ignored settings/secrets block (>2 MiB)
    {
        let path = dir.path().join("chatbox_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let session_count = 150usize;
        w.write_all(
            b"{\"settings\":{\"openaiKey\":\"sk-secret-streaming-never-read\",\"padding\":\"",
        )
        .unwrap();
        w.write_all(&vec![b'z'; 64 * 1024]).unwrap();
        w.write_all(b"\"},\"chat-sessions\":[").unwrap();
        for c in 0..session_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let msgs: Vec<_> = (0..4usize)
                .map(|m| {
                    let is_user = m % 2 == 0;
                    if is_user {
                        json!({
                            "id": format!("cb-m-{c}-{m}"),
                            "role": "user",
                            "content": format!("chatbox_scale_c{c}_m{m} {filler}"),
                            "timestamp": 1735689600000i64 + (c as i64 * 10_000) + (m as i64 * 1000)
                        })
                    } else {
                        json!({
                            "id": format!("cb-m-{c}-{m}"),
                            "role": "assistant",
                            "contentParts": [
                                { "type": "reasoning", "text": format!("Think cb {c}-{m}") },
                                { "type": "text", "text": format!("chatbox_scale_c{c}_m{m} {filler}") }
                            ],
                            "model": "openai/gpt-4.1",
                            "timestamp": 1735689600000i64 + (c as i64 * 10_000) + (m as i64 * 1000)
                        })
                    }
                })
                .collect();
            serde_json::to_writer(
                &mut w,
                &json!({
                    "id": format!("cb-sess-{c}"),
                    "name": format!("Chatbox Scale {c}"),
                    "messages": msgs
                }),
            )
            .unwrap();
        }
        w.write_all(b"]}").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Chatbox fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::Chatbox);
        assert_eq!(report.conversations_imported, session_count as u64);
        assert_eq!(report.messages_imported, (session_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (secret_hits, _) = store
            .search_messages("sk-secret-streaming-never-read", 5)
            .unwrap();
        assert!(secret_hits.is_empty());
        let (last_hits, _) = store.search_messages("chatbox_scale_c149_m3", 5).unwrap();
        assert_eq!(last_hits.len(), 1);
    }

    // 4. Open WebUI multi-megabyte branching export (150 chats x 4 nodes = 600 messages, >2 MiB)
    {
        let path = dir.path().join("openwebui_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let conv_count = 150usize;
        w.write_all(b"[").unwrap();
        for c in 0..conv_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let base_ts = 1735689600i64 + (c as i64 * 100);
            serde_json::to_writer(
                &mut w,
                &json!({
                    "id": format!("owui-scale-{c}"),
                    "title": format!("OpenWebUI Scale {c}"),
                    "created_at": base_ts,
                    "chat": {
                        "models": ["gpt-4.1"],
                        "history": {
                            "currentId": format!("ow-a2-{c}"),
                            "messages": {
                                format!("ow-u1-{c}"): {
                                    "id": format!("ow-u1-{c}"),
                                    "parentId": null,
                                    "childrenIds": [format!("ow-a1-{c}"), format!("ow-a2-{c}"), format!("ow-a3-{c}")],
                                    "role": "user",
                                    "content": format!("owui_scale_c{c}_u1 {filler}"),
                                    "timestamp": base_ts + 1
                                },
                                format!("ow-a1-{c}"): {
                                    "id": format!("ow-a1-{c}"),
                                    "parentId": format!("ow-u1-{c}"),
                                    "childrenIds": [],
                                    "role": "assistant",
                                    "content": format!("owui_scale_c{c}_a1 {filler}"),
                                    "timestamp": base_ts + 4
                                },
                                format!("ow-a2-{c}"): {
                                    "id": format!("ow-a2-{c}"),
                                    "parentId": format!("ow-u1-{c}"),
                                    "childrenIds": [],
                                    "role": "assistant",
                                    "content": format!("owui_scale_c{c}_a2 {filler}"),
                                    "reasoning": format!("OWUI reason {c}"),
                                    "timestamp": base_ts + 2
                                },
                                format!("ow-a3-{c}"): {
                                    "id": format!("ow-a3-{c}"),
                                    "parentId": format!("ow-u1-{c}"),
                                    "childrenIds": [],
                                    "role": "assistant",
                                    "content": format!("owui_scale_c{c}_a3 {filler}"),
                                    "timestamp": base_ts + 3
                                }
                            }
                        }
                    }
                }),
            )
            .unwrap();
        }
        w.write_all(b"]").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Open WebUI fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::OpenWebUi);
        assert_eq!(report.conversations_imported, conv_count as u64);
        assert_eq!(report.messages_imported, (conv_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (hits, _) = store.search_messages("owui_scale_c149_a2", 5).unwrap();
        assert_eq!(hits.len(), 1);
        let tree = store.load_tree(hits[0].conversation_id).unwrap();
        let active = tree.current_active_path();
        assert_eq!(active.len(), 2);
        assert!(active[1].content.contains("owui_scale_c149_a2"));
        assert_eq!(active[1].reasoning.as_deref(), Some("OWUI reason 149"));
        let (idx, total, _) = tree.siblings(active[1].id);
        assert_eq!((idx, total), (1, 3));
    }

    // 5. Shale JSON multi-megabyte bulk array (150 conversations x 4 messages = 600 messages, >2 MiB)
    {
        let path = dir.path().join("shale_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let conv_count = 150usize;
        let t0 = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();
        w.write_all(b"[").unwrap();
        for c in 0..conv_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let mut conv = Conversation::new(format!("Shale Bulk {c}"));
            conv.created_at = t0 + Duration::seconds(c as i64 * 10);
            conv.updated_at = conv.created_at + Duration::seconds(4);
            let conv_id = conv.id;
            let mut tree = ConversationTree::new(conv);
            let mut parent = None;
            for m in 0..4usize {
                let mut msg = if m % 2 == 0 {
                    Message::user(conv_id, parent, format!("shale_scale_c{c}_m{m} {filler}"))
                } else {
                    Message::assistant(
                        conv_id,
                        parent,
                        ProviderKind::OpenAi,
                        "gpt-4.1",
                        format!("shale_scale_c{c}_m{m} {filler}"),
                        MessageStatus::Complete,
                    )
                };
                msg.created_at = t0 + Duration::seconds(c as i64 * 10 + m as i64);
                parent = Some(tree.insert_message(msg).unwrap());
            }
            let exported = export_conversation_json(&tree).unwrap();
            w.write_all(exported.as_bytes()).unwrap();
        }
        w.write_all(b"]").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Shale JSON fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::ShaleJson);
        assert_eq!(report.conversations_imported, conv_count as u64);
        assert_eq!(report.messages_imported, (conv_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (hits, _) = store.search_messages("shale_scale_c149_m3", 5).unwrap();
        assert_eq!(hits.len(), 1);
        let tree = store.load_tree(hits[0].conversation_id).unwrap();
        assert_eq!(tree.conversation().title, "Shale Bulk 149");
        assert_eq!(tree.len(), 4);
    }
}

#[test]
fn streaming_multi_batch_rollback_on_max_messages_truncation_depth_and_utf8() {
    let dir = tempdir().unwrap();

    // Build 100 Claude conversations x 4 messages = 400 messages (spans >1 batch of 64).
    let build_claude_array = |count: usize, pad: &str| -> Vec<u8> {
        let items: Vec<_> = (0..count)
            .map(|c| {
                json!({
                    "uuid": format!("rb-conv-{c}"),
                    "name": format!("Rollback Chat {c}"),
                    "chat_messages": [
                        { "uuid": format!("rb-m-{c}-0"), "sender": "human", "text": format!("rollback_tok_{c}_0 {pad}") },
                        { "uuid": format!("rb-m-{c}-1"), "sender": "assistant", "text": format!("rollback_tok_{c}_1 {pad}") },
                        { "uuid": format!("rb-m-{c}-2"), "sender": "human", "text": format!("rollback_tok_{c}_2 {pad}") },
                        { "uuid": format!("rb-m-{c}-3"), "sender": "assistant", "text": format!("rollback_tok_{c}_3 {pad}") }
                    ]
                })
            })
            .collect();
        serde_json::to_vec(&items).unwrap()
    };

    // 1. Exceeding max_messages AFTER batch 1 (64 conversations = 256 messages) was committed
    //    rolls back all previously committed batches atomically.
    {
        let payload = build_claude_array(100, "hello");
        let path = dir.path().join("rollback_max_msgs.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(
                &path,
                ImportOptions {
                    max_messages: 320,
                    ..ImportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("message count")));
        assert!(store.list_conversations().unwrap().is_empty());
        let (hits, _) = store.search_messages("rollback_tok_0_0", 5).unwrap();
        assert!(hits.is_empty());
    }

    // 2. Truncated JSON AFTER batch 1 was committed rolls back cleanly.
    {
        let mut payload = build_claude_array(100, "hello");
        payload.truncate(payload.len() - 40);
        let path = dir.path().join("rollback_truncated.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(
                &path,
                ImportOptions {
                    format_override: Some(ImportSourceFormat::Claude),
                    ..ImportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(_)));
        assert!(store.list_conversations().unwrap().is_empty());
        let (hits, _) = store.search_messages("rollback_tok_0_0", 5).unwrap();
        assert!(hits.is_empty());
    }

    // 3. Invalid UTF-8 located beyond FORMAT_SNIFF_PREFIX_BYTES (256 KiB) is rejected
    //    cleanly during streaming and rolls back any prior batches.
    {
        let pad = "a".repeat(1200);
        let mut payload = build_claude_array(80, &pad);
        assert!(payload.len() > FORMAT_SNIFF_PREFIX_BYTES);
        // Corrupt a byte near the tail (well past the 256 KiB sniff prefix).
        let idx = payload.len() - 25;
        payload[idx] = 0xFF;
        let path = dir.path().join("rollback_bad_utf8.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("UTF-8")));
        assert!(store.list_conversations().unwrap().is_empty());
    }

    // 4. Excessive JSON nesting depth beyond the sniff prefix is rejected and rolled back.
    {
        let pad = "a".repeat(1200);
        let mut payload = build_claude_array(80, &pad);
        // Replace closing `]` with a deeply nested trailing entry.
        payload.pop();
        payload.extend_from_slice(b",{\"uuid\":\"deep\",\"chat_messages\":[],\"extra\":");
        for _ in 0..24 {
            payload.extend_from_slice(b"{\"a\":");
        }
        payload.push(b'1');
        payload.extend(std::iter::repeat_n(b'}', 24));
        payload.extend_from_slice(b"}]");
        let path = dir.path().join("rollback_depth.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(
                &path,
                ImportOptions {
                    max_json_depth: 16,
                    ..ImportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("nesting depth")));
        assert!(store.list_conversations().unwrap().is_empty());
    }
}

#[test]
fn shale_json_bulk_array_skips_invalid_and_future_version_entries_while_streaming() {
    let store = mem_store();
    let (_, j1) = sample_shale_tree_and_json();
    let (_, j2) = sample_shale_tree_and_json();
    let v1: serde_json::Value = serde_json::from_str(&j1).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&j2).unwrap();
    let mut future = v1.clone();
    future["version"] = json!(99);
    let wrong_format = json!({
        "format": "other.app",
        "version": 1,
        "conversation": {},
        "messages": []
    });

    let bulk = serde_json::to_string(&json!([v1, future, 42, wrong_format, v2])).unwrap();
    let report = store
        .import_auto(bulk.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::ShaleJson);
    assert_eq!(report.conversations_imported, 2);
    assert_eq!(report.messages_imported, 6);
    assert_eq!(report.skipped, 3);
    assert_eq!(report.warnings.len(), 3);
}
