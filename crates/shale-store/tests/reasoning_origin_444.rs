//! Issue #444: a message keeps the origin of its reasoning, and rows from before
//! the origin was stored load as unknown.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::{Connection, params};
use shale_core::{Conversation, Message, MessageStatus, ProviderKind};
use shale_store::{MemorySecretStore, Store, migrations};
use tempfile::tempdir;

fn reply(conversation: &Conversation) -> Message {
    let mut msg = Message::assistant(
        conversation.id,
        None,
        ProviderKind::OpenAiCompatible,
        "deepseek-v4-pro",
        "Done.",
        MessageStatus::Complete,
    );
    msg.reasoning = Some("Think.".into());
    msg
}

#[test]
fn reasoning_origin_survives_insert_update_and_tree_load() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("Origins");
    store.create_conversation(&conv).unwrap();

    let mut msg = reply(&conv);
    msg.reasoning_origin = Some("origin-a".into());
    store.insert_message(&msg).unwrap();
    let loaded = store.get_message(msg.id).unwrap();
    assert_eq!(loaded.reasoning_origin, msg.reasoning_origin);

    msg.reasoning_origin = Some("origin-b".into());
    store.update_message(&msg).unwrap();
    let tree = store.load_tree(conv.id).unwrap();
    let loaded = tree.get(msg.id).unwrap();
    assert_eq!(loaded.reasoning_origin, msg.reasoning_origin);
    assert_eq!(loaded.reasoning, msg.reasoning);
}

#[test]
fn rows_from_before_the_migration_have_an_unknown_origin() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("old.db");
    let conv = Conversation::new("Old chat");
    let msg = reply(&conv);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL, applied_at INTEGER NOT NULL
            );",
        )
        .unwrap();
        // Later triggers need an SQL function that a plain connection does not have.
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version <= 8) {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at)
             VALUES (?1, 'Old chat', 0, 1000, 1000)",
            [conv.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, reasoning, status_json, created_at)
             VALUES (?1, ?2, 'assistant', 'Done.', 'Think.', '{\"status\":\"complete\"}', 1000)",
            [msg.id.to_string(), conv.id.to_string()],
        )
        .unwrap();
    }
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let loaded = store.get_message(msg.id).unwrap();
    assert_eq!(loaded.reasoning.as_deref(), Some("Think."));
    assert_eq!(loaded.reasoning_origin, None);
}
