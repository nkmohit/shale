//! Regression for issue #148: failed messages and arena columns must persist
//! `MessageStatus::Error`, and pre-fix unit-variant `status_json` rows must
//! still load.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::{Connection, params};
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, Message, MessageStatus, ModelParams, ProviderKind,
};
use shale_store::{MemorySecretStore, Store, migrations};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store")
}

#[test]
fn error_status_persists_on_messages_and_arena_columns() {
    let store = mem_store();
    let conv = Conversation::new("Failed generation");
    store.create_conversation(&conv).unwrap();

    let reason = "authentication failed: Anthropic: API key is not configured";
    let msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "",
        MessageStatus::Error(reason.into()),
    );
    store
        .insert_message(&msg)
        .expect("inserting an error status must succeed");
    assert_eq!(store.get_message(msg.id).unwrap().status, msg.status);

    let mut updated = msg.clone();
    updated.status = MessageStatus::Error("rate limited: slow down".into());
    store.update_message(&updated).unwrap();
    assert_eq!(
        store.get_message(msg.id).unwrap().status,
        MessageStatus::Error("rate limited: slow down".into())
    );

    store
        .update_message_status(msg.id, &MessageStatus::Error("network error: reset".into()))
        .unwrap();
    assert_eq!(
        store.get_message(msg.id).unwrap().status,
        MessageStatus::Error("network error: reset".into())
    );

    let mut column = ArenaColumn::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        ModelParams::default(),
    );
    column.status = MessageStatus::Error(reason.into());
    let session = ArenaSession::new("compare models", vec![column]).unwrap();
    store
        .save_arena_session(&session)
        .expect("saving an arena column error must succeed");
    let loaded = store.load_arena_session(session.id).unwrap();
    assert_eq!(loaded.columns[0].status, session.columns[0].status);
}

#[test]
fn legacy_streaming_status_row_reloads_after_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy-status.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let msg_id = {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        let conv = Conversation::new("Legacy row");
        store.create_conversation(&conv).unwrap();
        let msg = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            "",
            MessageStatus::Streaming,
        );
        store.insert_message(&msg).unwrap();
        msg.id
    };

    {
        let mut conn = Connection::open(&db_path).unwrap();
        // Writes to `messages` fire triggers that call an application-defined SQL
        // function, which `migrations::run` registers on the connection.
        migrations::run(&mut conn).unwrap();
        let changed = conn
            .execute(
                "UPDATE messages SET status_json = ?2 WHERE id = ?1",
                params![msg_id.to_string(), r#"{"status":"streaming"}"#],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    let store = Store::open(&db_path, secrets).unwrap();
    assert_eq!(
        store.get_message(msg_id).unwrap().status,
        MessageStatus::Streaming
    );
}
