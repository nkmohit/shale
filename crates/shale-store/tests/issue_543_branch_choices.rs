//! Regression tests for issue #543: the child last viewed at each fork must
//! survive reloading a conversation from SQLite.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{Connection, params};
use shale_core::{
    Conversation, ConversationId, ConversationTree, Message, MessageId, MessageStatus, ProviderKind,
};
use shale_store::{MemorySecretStore, Store, migrations};

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(seconds)
}

fn user(conv: ConversationId, parent: Option<MessageId>, text: &str, seconds: i64) -> Message {
    let mut msg = Message::user(conv, parent, text);
    msg.created_at = at(seconds);
    msg
}

fn assistant(conv: ConversationId, parent: MessageId, text: &str, seconds: i64) -> Message {
    let mut msg = Message::assistant(
        conv,
        Some(parent),
        ProviderKind::OpenAi,
        "gpt-4.1",
        text,
        MessageStatus::Complete,
    );
    msg.created_at = at(seconds);
    msg
}

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

/// Messages of the conversation in the issue, before A1 is regenerated.
struct Fork {
    conversation: Conversation,
    u1: Message,
    a1: Message,
    u2a: Message,
    a2a: Message,
    u2b: Message,
    a2b: Message,
}

impl Fork {
    fn new() -> Self {
        let conversation = Conversation::new("Branches");
        let conv = conversation.id;
        let u1 = user(conv, None, "u1", 0);
        let a1 = assistant(conv, u1.id, "a1", 1);
        let u2a = user(conv, Some(a1.id), "u2a", 2);
        let a2a = assistant(conv, u2a.id, "a2a", 3);
        let u2b = user(conv, Some(a1.id), "u2b", 4);
        let a2b = assistant(conv, u2b.id, "a2b", 5);
        Self {
            conversation,
            u1,
            a1,
            u2a,
            a2a,
            u2b,
            a2b,
        }
    }

    fn messages(&self) -> [&Message; 6] {
        [
            &self.u1, &self.a1, &self.u2a, &self.a2a, &self.u2b, &self.a2b,
        ]
    }

    /// Regenerates A1 in `store`, which moves the active path off the U2 fork.
    fn regenerate_a1(&self, store: &Store) -> MessageId {
        let msg = assistant(self.conversation.id, self.u1.id, "a1 regenerated", 6);
        store.insert_message(&msg).unwrap();
        store
            .set_active_leaf(self.conversation.id, Some(msg.id))
            .unwrap();
        msg.id
    }
}

#[test]
fn branch_choice_recorded_by_set_active_leaf_survives_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let fork = Fork::new();
    let conv = fork.conversation.id;

    // Follow the same steps as the engine: each turn and each switch ends in
    // `set_active_leaf`.
    let store = Store::open(&path, secrets.clone()).unwrap();
    store.create_conversation(&fork.conversation).unwrap();
    for (prompt, reply) in [
        (&fork.u1, &fork.a1),
        (&fork.u2a, &fork.a2a),
        (&fork.u2b, &fork.a2b),
    ] {
        store.insert_message(prompt).unwrap();
        store.insert_message(reply).unwrap();
        store.set_active_leaf(conv, Some(reply.id)).unwrap();
    }
    store.set_active_leaf(conv, Some(fork.a2a.id)).unwrap();
    let a1_regenerated = fork.regenerate_a1(&store);
    drop(store);

    let store = Store::open(&path, secrets).unwrap();
    let mut reloaded = store.load_tree(conv).unwrap();
    assert_eq!(reloaded.conversation().active_leaf, Some(a1_regenerated));
    assert_eq!(
        reloaded.switch_sibling(a1_regenerated, -1).unwrap(),
        fork.a2a.id
    );

    // A later choice at the same fork replaces the earlier one.
    store.set_active_leaf(conv, Some(fork.a2b.id)).unwrap();
    store.set_active_leaf(conv, Some(a1_regenerated)).unwrap();
    let mut reloaded = store.load_tree(conv).unwrap();
    assert_eq!(
        reloaded.switch_sibling(a1_regenerated, -1).unwrap(),
        fork.a2b.id
    );
}

#[test]
fn save_tree_round_trips_branch_choices_and_delete_removes_them() {
    let fork = Fork::new();
    let conv = fork.conversation.id;
    let mut tree = ConversationTree::new(fork.conversation.clone());
    for msg in fork.messages() {
        tree.insert_message(msg.clone()).unwrap();
    }
    tree.switch_to_branch(fork.u2a.id).unwrap();
    let a1_regenerated = tree
        .insert_message(assistant(conv, fork.u1.id, "a1 regenerated", 6))
        .unwrap();

    let store = mem_store();
    store.save_tree(&tree).unwrap();
    let mut reloaded = store.load_tree(conv).unwrap();
    assert_eq!(
        reloaded.switch_sibling(a1_regenerated, -1).unwrap(),
        fork.a2a.id
    );

    // Saving the same ids again would hit the primary key if rows were left behind.
    assert!(store.delete_conversation(conv).unwrap());
    store.save_tree(&tree).unwrap();
}

#[test]
fn migration_records_the_active_path_of_existing_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shale.db");
    let fork = Fork::new();
    let conv = fork.conversation.id;

    // A database from before `branch_choices` existed, left on U2a / A2a.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version    INTEGER PRIMARY KEY NOT NULL,
                name       TEXT NOT NULL,
                applied_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        // The number of the last version without the table, whatever number the
        // migration itself has. Later ones may need functions this connection lacks.
        for m in migrations::MIGRATIONS.iter().take_while(|m| m.version <= 8) {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at, active_leaf)
             VALUES (?1, 'Branches', 0, 0, ?2)",
            params![conv.to_string(), fork.a2a.id.to_string()],
        )
        .unwrap();
        for msg in fork.messages() {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, parent_id, role, content,
                                       status_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    msg.id.to_string(),
                    conv.to_string(),
                    msg.parent_id.map(|p| p.to_string()),
                    msg.role.to_string(),
                    msg.content,
                    serde_json::to_string(&msg.status).unwrap(),
                    msg.created_at.timestamp_micros(),
                ],
            )
            .unwrap();
        }
        // A conversation without a fork has nothing to choose.
        conn.execute_batch(
            "INSERT INTO conversations (id, title, created_at, updated_at, active_leaf)
             VALUES ('00000000-0000-4000-8000-000000000001', 'Linear', 0, 0,
                     '00000000-0000-4000-8000-000000000003');
             INSERT INTO messages (id, conversation_id, parent_id, role, content,
                                   status_json, created_at)
             VALUES ('00000000-0000-4000-8000-000000000002',
                     '00000000-0000-4000-8000-000000000001', NULL, 'user', 'q',
                     '{\"status\":\"complete\"}', 0),
                    ('00000000-0000-4000-8000-000000000003',
                     '00000000-0000-4000-8000-000000000001',
                     '00000000-0000-4000-8000-000000000002', 'assistant', 'a',
                     '{\"status\":\"complete\"}', 1);",
        )
        .unwrap();
    }

    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let rows: Vec<(String, String)> = Connection::open(&path)
        .unwrap()
        .prepare("SELECT parent_id, child_id FROM branch_choices")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, [(fork.a1.id.to_string(), fork.u2a.id.to_string())]);
    let a1_regenerated = fork.regenerate_a1(&store);
    let mut reloaded = store.load_tree(conv).unwrap();
    assert_eq!(
        reloaded.switch_sibling(a1_regenerated, -1).unwrap(),
        fork.a2a.id
    );
}

#[test]
fn a_sibling_stored_without_being_activated_does_not_take_over_its_fork() {
    let store = mem_store();
    let fork = Fork::new();
    let conv = fork.conversation.id;
    store.create_conversation(&fork.conversation).unwrap();
    for msg in [&fork.u1, &fork.a1, &fork.u2a, &fork.a2a] {
        store.insert_message(msg).unwrap();
    }
    store.set_active_leaf(conv, Some(fork.a2a.id)).unwrap();

    // On the active path: U2b is stored, but the step that activates it never runs.
    store.insert_message(&fork.u2b).unwrap();
    let a1_regenerated = fork.regenerate_a1(&store);

    // Off the active path, and in a batch: A2a was the only reply to U2a until now.
    let late_replies = [
        assistant(conv, fork.u2a.id, "a2c", 7),
        assistant(conv, fork.u2a.id, "a2d", 8),
    ];
    store.insert_messages(&late_replies).unwrap();

    let mut reloaded = store.load_tree(conv).unwrap();
    assert_eq!(reloaded.conversation().active_leaf, Some(a1_regenerated));
    assert_eq!(
        reloaded.switch_sibling(a1_regenerated, -1).unwrap(),
        fork.a2a.id
    );
}

#[test]
fn a_branch_is_remembered_when_left_after_active_leaf_was_moved_directly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shale.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let fork = Fork::new();
    let conv = fork.conversation.id;
    store.create_conversation(&fork.conversation).unwrap();
    for msg in fork.messages() {
        store.insert_message(msg).unwrap();
    }
    store.set_active_leaf(conv, Some(fork.a2b.id)).unwrap();

    // For example an older Shale that still has the database open.
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE conversations SET active_leaf = ?2 WHERE id = ?1",
            params![conv.to_string(), fork.a2a.id.to_string()],
        )
        .unwrap();

    let a1_regenerated = fork.regenerate_a1(&store);
    let mut reloaded = store.load_tree(conv).unwrap();
    assert_eq!(
        reloaded.switch_sibling(a1_regenerated, -1).unwrap(),
        fork.a2a.id
    );
}
