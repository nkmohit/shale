#![allow(clippy::expect_used, clippy::unwrap_used)]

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

mod chatbox_and_inline_markup;
mod embedded_documents;
mod entry_by_entry;
mod markdown_and_jsonl;
mod provider_formats;
mod shale_json_round_trip;
mod validation_and_limits;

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
        blob_sha256: None,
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
        provider_cost_usd: None,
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
