//! Persistence, upgrade, and export-redaction tests for `StreamErrorKind` (#558).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::Connection;
use shale_core::{
    Conversation, ConversationTree, Message, MessageStatus, ProviderKind, StreamErrorKind,
};
use shale_store::{MemorySecretStore, Store, export_conversation_json, migrations};
use tempfile::tempdir;

#[test]
fn error_kind_round_trips_and_clears_when_status_stops_being_error() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("Error persistence");
    let mut tree = ConversationTree::new(conv.clone());
    let user = Message::user(conv.id, None, "hello");
    let user_id = tree.insert_message(user).unwrap();
    store.save_tree(&tree).unwrap();

    let kinds = [
        StreamErrorKind::Auth {
            provider: Some(ProviderKind::OpenAi),
            missing_key: false,
        },
        StreamErrorKind::RateLimited {
            retry_after_secs: Some(60),
        },
        StreamErrorKind::ContextTooLong,
        StreamErrorKind::ModelNotFound,
        StreamErrorKind::Unreachable {
            base_url: Some("http://127.0.0.1:11434".into()),
            is_local: true,
        },
        StreamErrorKind::ContentFilter,
        StreamErrorKind::Overloaded {
            retry_after_secs: Some(5),
        },
        StreamErrorKind::ProviderRejected,
        StreamErrorKind::Interrupted,
        StreamErrorKind::Other,
    ];

    for kind in kinds {
        let mut msg = Message::assistant(
            conv.id,
            Some(user_id),
            ProviderKind::OpenAi,
            "gpt-4o",
            "",
            MessageStatus::Error("details".into()),
        );
        msg.error_kind = Some(kind.clone());
        store.insert_message(&msg).unwrap();
        let loaded = store.get_message(msg.id).unwrap();
        assert_eq!(loaded.error_kind.as_ref(), Some(&kind));
        assert_eq!(loaded.status, MessageStatus::Error("details".into()));

        store
            .update_message_status(msg.id, &MessageStatus::Complete)
            .unwrap();
        let cleared = store.get_message(msg.id).unwrap();
        assert_eq!(cleared.error_kind, None);
    }

    let mut msg = Message::assistant(
        conv.id,
        Some(user_id),
        ProviderKind::Ollama,
        "llama3",
        "",
        MessageStatus::Error("Ollama: connection refused".into()),
    );
    msg.error_kind = Some(StreamErrorKind::Unreachable {
        base_url: Some("http://private-host.internal:11434".into()),
        is_local: true,
    });
    store.insert_message(&msg).unwrap();
    let loaded_tree = store.load_tree(conv.id).unwrap();
    let exported = export_conversation_json(&loaded_tree).unwrap();
    assert!(
        !exported.contains("private-host.internal"),
        "private unreachable base_url leaked in export: {exported}"
    );
}

#[test]
fn upgrading_from_v25_preserves_legacy_error_rows_with_none_error_kind() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy_v25.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        let v25 = include_str!("fixtures/schema_v25.sql").replace("\r\n", "\n");
        conn.execute_batch(&v25).unwrap();
        conn.create_scalar_function(
            "shale_fts_text",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| ctx.get::<String>(0),
        )
        .unwrap();
        conn.execute_batch(
            r#"
            INSERT INTO conversations (id, title, pinned, created_at, updated_at, active_leaf)
            VALUES ('00000000-0000-4000-8000-000000000010', 'Legacy', 0, 1000, 2000,
                    '00000000-0000-4000-8000-000000000011');
            INSERT INTO messages (id, conversation_id, parent_id, role, content, status_json, status, created_at)
            VALUES ('00000000-0000-4000-8000-000000000011', '00000000-0000-4000-8000-000000000010',
                    NULL, 'assistant', '', '{"status":"error","message":"HTTP 500: boom"}', 'error', 2000);
            "#,
        )
        .unwrap();
        assert_eq!(migrations::current_version(&conn).unwrap(), 25);
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );
    let conv_id = "00000000-0000-4000-8000-000000000010".parse().unwrap();
    let tree = store.load_tree(conv_id).unwrap();
    let msg_id = "00000000-0000-4000-8000-000000000011".parse().unwrap();
    let msg = tree.get(msg_id).unwrap();
    assert_eq!(msg.status, MessageStatus::Error("HTTP 500: boom".into()));
    assert_eq!(msg.error_kind, None);
}
