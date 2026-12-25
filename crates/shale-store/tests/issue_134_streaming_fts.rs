//! Regression tests for issue #134: streaming checkpoints must append deltas
//! without churning FTS5 while `pending`/`streaming`, and index into FTS5 once
//! when finalized (`complete`, `cancelled`, `error`) or crash-recovered.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::{Connection, params};
use shale_core::{Conversation, Message, MessageId, MessageStatus, ProviderKind, StopReason};
use shale_store::{MemorySecretStore, Store, StoreError, migrations};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store")
}

fn fts_row_count(db_path: &std::path::Path) -> i64 {
    let conn = Connection::open(db_path).expect("open sqlite for inspection");
    conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
        .expect("count messages_fts")
}

fn fts_segment_rows(db_path: &std::path::Path) -> i64 {
    let conn = Connection::open(db_path).expect("open sqlite for inspection");
    conn.query_row("SELECT COUNT(*) FROM messages_fts_data", [], |r| r.get(0))
        .expect("count messages_fts_data")
}

#[test]
fn streaming_checkpoints_do_not_churn_fts5_and_index_once_on_finalize() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("stream-fts.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).expect("open store");

    let conv = Conversation::new("Long Streaming Answer");
    store.create_conversation(&conv).unwrap();

    let user = Message::user(conv.id, None, "Explain SQLite WAL and FTS5.");
    store.insert_message(&user).unwrap();
    assert_eq!(fts_row_count(&db_path), 1);

    let mut assistant = Message::assistant(
        conv.id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "",
        MessageStatus::Streaming,
    );
    store.insert_message(&assistant).unwrap();
    assert_eq!(
        fts_row_count(&db_path),
        1,
        "inserting a streaming placeholder must not insert into messages_fts"
    );

    let baseline_segments = fts_segment_rows(&db_path);

    // Simulate 80 periodic streaming checkpoints using append_message_content.
    let mut expected_content = String::new();
    let mut expected_reasoning = String::new();
    for i in 0..80 {
        let content_chunk = format!("chunk_{i}_alpha café ");
        let reasoning_chunk = (i % 4 == 0).then(|| format!("thought_{i} "));
        store
            .append_message_content(assistant.id, &content_chunk, reasoning_chunk.as_deref())
            .unwrap();
        expected_content.push_str(&content_chunk);
        if let Some(ref r) = reasoning_chunk {
            expected_reasoning.push_str(r);
        }
    }

    // Even a full update_message_content while still streaming must not touch FTS5.
    expected_content.push_str("tail_marker_omega");
    store
        .update_message_content(assistant.id, &expected_content, Some(&expected_reasoning))
        .unwrap();

    assert_eq!(
        fts_row_count(&db_path),
        1,
        "streaming checkpoints must not add rows to messages_fts"
    );
    assert_eq!(
        fts_segment_rows(&db_path),
        baseline_segments,
        "streaming checkpoints must not churn messages_fts_data segments"
    );
    assert!(
        store
            .search_messages("chunk_0_alpha", 10)
            .unwrap()
            .0
            .is_empty(),
        "in-progress message must not appear in FTS5 search before finalization"
    );

    // Verify stored message content and reasoning match all accumulated deltas.
    let mid_stream = store.get_message(assistant.id).unwrap();
    assert_eq!(mid_stream.content, expected_content);
    assert_eq!(
        mid_stream.reasoning.as_deref(),
        Some(expected_reasoning.as_str())
    );
    assert_eq!(mid_stream.status, MessageStatus::Streaming);

    // Finalize the message once: now it must be indexed into FTS5.
    assistant.content = expected_content;
    assistant.reasoning = Some(expected_reasoning);
    assistant.status = MessageStatus::Complete;
    store.update_message(&assistant).unwrap();

    assert_eq!(fts_row_count(&db_path), 2);
    for needle in ["chunk_0_alpha", "chunk_79_alpha", "tail_marker_omega"] {
        let (hits, _) = store.search_messages(needle, 10).unwrap();
        assert_eq!(
            hits.len(),
            1,
            "expected finalized message to match {needle}"
        );
        assert_eq!(hits[0].message_id, Some(assistant.id));
    }
}

#[test]
fn stop_cancel_and_error_transitions_index_streamed_content_in_fts5() {
    let store = mem_store();
    let conv = Conversation::new("Stop And Error Indexing");
    store.create_conversation(&conv).unwrap();

    // 1. Streaming -> Cancelled via update_message_status (stop button / race path).
    let cancelled_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    store.insert_message(&cancelled_msg).unwrap();
    store
        .append_message_content(cancelled_msg.id, "partial cancelled quantum_giraffe", None)
        .unwrap();
    assert!(
        store
            .search_messages("quantum_giraffe", 10)
            .unwrap()
            .0
            .is_empty()
    );
    store
        .update_message_status(cancelled_msg.id, &MessageStatus::Cancelled)
        .unwrap();
    let (hits, _) = store.search_messages("quantum_giraffe", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, Some(cancelled_msg.id));

    // 2. Streaming -> Error via update_message_status.
    let error_msg = Message::assistant(
        conv.id,
        Some(cancelled_msg.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    store.insert_message(&error_msg).unwrap();
    store
        .append_message_content(error_msg.id, "partial failed nebula_platypus", None)
        .unwrap();
    assert!(
        store
            .search_messages("nebula_platypus", 10)
            .unwrap()
            .0
            .is_empty()
    );
    store
        .update_message_status(error_msg.id, &MessageStatus::Error("stream reset".into()))
        .unwrap();
    let (hits, _) = store.search_messages("nebula_platypus", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, Some(error_msg.id));

    // 3. Pending -> Streaming -> Complete only indexes on Complete.
    let pending_msg = Message::assistant(
        conv.id,
        Some(error_msg.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "initial pending_narwhal",
        MessageStatus::Pending,
    );
    store.insert_message(&pending_msg).unwrap();
    assert!(
        store
            .search_messages("pending_narwhal", 10)
            .unwrap()
            .0
            .is_empty()
    );
    store
        .update_message_status(pending_msg.id, &MessageStatus::Streaming)
        .unwrap();
    assert!(
        store
            .search_messages("pending_narwhal", 10)
            .unwrap()
            .0
            .is_empty()
    );
    store
        .update_message_status(pending_msg.id, &MessageStatus::Complete)
        .unwrap();
    let (hits, _) = store.search_messages("pending_narwhal", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, Some(pending_msg.id));

    // 4. A reply that ended early is searchable, and Continue re-indexes the longer text.
    let ended_early = MessageStatus::EndedEarly(StopReason::OutputLimit);
    let mut truncated_msg = Message::assistant(
        conv.id,
        Some(pending_msg.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "truncated_walrus",
        ended_early.clone(),
    );
    store.insert_message(&truncated_msg).unwrap();
    assert_eq!(
        store.get_message(truncated_msg.id).unwrap().status,
        ended_early
    );
    assert_eq!(
        store
            .search_messages("truncated_walrus", 10)
            .unwrap()
            .0
            .len(),
        1
    );
    store
        .update_message_status(truncated_msg.id, &MessageStatus::Streaming)
        .unwrap();
    truncated_msg.content.push_str(" resumed_ibex");
    truncated_msg.status = MessageStatus::Complete;
    store.update_message(&truncated_msg).unwrap();
    for word in ["truncated_walrus", "resumed_ibex"] {
        let (hits, _) = store.search_messages(word, 10).unwrap();
        assert_eq!(hits.len(), 1, "{word}");
        assert_eq!(hits[0].message_id, Some(truncated_msg.id));
    }
}

#[test]
fn crash_recovery_indexes_interrupted_pending_and_streaming_messages_in_fts5() {
    let store = mem_store();
    let conv = Conversation::new("Crash Recovery FTS");
    store.create_conversation(&conv).unwrap();

    let streaming_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "",
        MessageStatus::Streaming,
    );
    let pending_msg = Message::assistant(
        conv.id,
        Some(streaming_msg.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "queued_phoenix_token",
        MessageStatus::Pending,
    );
    store.insert_message(&streaming_msg).unwrap();
    store
        .append_message_content(streaming_msg.id, "checkpointed_albatross_token", None)
        .unwrap();
    store.insert_message(&pending_msg).unwrap();

    assert!(
        store
            .search_messages("checkpointed_albatross_token", 10)
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        store
            .search_messages("queued_phoenix_token", 10)
            .unwrap()
            .0
            .is_empty()
    );

    let recovered = store.recover_interrupted_messages().unwrap();
    assert_eq!(recovered, 2);

    assert_eq!(
        store.get_message(streaming_msg.id).unwrap().status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(pending_msg.id).unwrap().status,
        MessageStatus::Cancelled
    );

    let (hits_a, _) = store
        .search_messages("checkpointed_albatross_token", 10)
        .unwrap();
    assert_eq!(hits_a.len(), 1);
    assert_eq!(hits_a[0].message_id, Some(streaming_msg.id));

    let (hits_b, _) = store.search_messages("queued_phoenix_token", 10).unwrap();
    assert_eq!(hits_b.len(), 1);
    assert_eq!(hits_b[0].message_id, Some(pending_msg.id));
}

#[test]
fn finalized_edits_update_fts5_and_reopening_to_streaming_clears_fts5() {
    let store = mem_store();
    let conv = Conversation::new("Finalized Edit Sync");
    store.create_conversation(&conv).unwrap();

    let msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "original_cobalt_text",
        MessageStatus::Complete,
    );
    store.insert_message(&msg).unwrap();
    assert_eq!(
        store
            .search_messages("original_cobalt_text", 10)
            .unwrap()
            .0
            .len(),
        1
    );

    // Editing a finalized message updates FTS5 immediately.
    store
        .update_message_content(msg.id, "revised_crimson_text", Some("reasoning note"))
        .unwrap();
    assert!(
        store
            .search_messages("original_cobalt_text", 10)
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(
        store
            .search_messages("revised_crimson_text", 10)
            .unwrap()
            .0
            .len(),
        1
    );

    // Updating only reasoning leaves the finalized FTS5 row intact.
    store
        .update_message_content(msg.id, "revised_crimson_text", Some("updated reasoning"))
        .unwrap();
    assert_eq!(
        store
            .search_messages("revised_crimson_text", 10)
            .unwrap()
            .0
            .len(),
        1
    );

    // Transitioning back to Streaming removes the FTS5 row until finalized again.
    store
        .update_message_status(msg.id, &MessageStatus::Streaming)
        .unwrap();
    assert!(
        store
            .search_messages("revised_crimson_text", 10)
            .unwrap()
            .0
            .is_empty()
    );
    store
        .update_message_status(msg.id, &MessageStatus::Complete)
        .unwrap();
    assert_eq!(
        store
            .search_messages("revised_crimson_text", 10)
            .unwrap()
            .0
            .len(),
        1
    );
}

#[test]
fn v4_to_v5_migration_cleans_in_progress_fts_rows_and_defers_future_checkpoints() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("upgrade-v4-v5.db");

    let conv = Conversation::new("Upgrade Test");
    let complete_msg = Message::user(conv.id, None, "persisted_v4_complete_term");
    let streaming_msg = Message::assistant(
        conv.id,
        Some(complete_msg.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "persisted_v4_streaming_term",
        MessageStatus::Streaming,
    );

    // Construct a schema v4 database manually using MIGRATIONS[..4].
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version    INTEGER PRIMARY KEY NOT NULL,
                name       TEXT NOT NULL,
                applied_at INTEGER NOT NULL
            );",
        )
        .unwrap();
        for m in &migrations::MIGRATIONS[..4] {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        let now = chrono::Utc::now().timestamp_micros();
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at)
             VALUES (?1, ?2, 0, ?3, ?3)",
            params![conv.id.to_string(), conv.title, now],
        )
        .unwrap();
        for m in [&complete_msg, &streaming_msg] {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, parent_id, role, content, status_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    m.id.to_string(),
                    m.conversation_id.to_string(),
                    m.parent_id.map(|id| id.to_string()),
                    serde_json::to_string(&m.role).unwrap().trim_matches('"'),
                    m.content,
                    serde_json::to_string(&m.status).unwrap(),
                    now,
                ],
            )
            .unwrap();
        }
        // Under v4 triggers, both rows were indexed in messages_fts.
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    // Opening via Store::open runs migration V5.
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );
    assert_eq!(fts_row_count(&db_path), 1);

    // Complete row remains searchable; in-progress row was purged from FTS5.
    assert_eq!(
        store
            .search_messages("persisted_v4_complete_term", 10)
            .unwrap()
            .0
            .len(),
        1
    );
    assert!(
        store
            .search_messages("persisted_v4_streaming_term", 10)
            .unwrap()
            .0
            .is_empty()
    );

    // Further streaming checkpoints do not re-insert into FTS5.
    store
        .append_message_content(streaming_msg.id, " extra_v5_delta", None)
        .unwrap();
    assert_eq!(fts_row_count(&db_path), 1);

    // Recovery indexes the full accumulated content (v4 + v5 delta).
    assert_eq!(store.recover_interrupted_messages().unwrap(), 1);
    assert_eq!(fts_row_count(&db_path), 2);
    assert_eq!(
        store
            .search_messages("persisted_v4_streaming_term extra_v5_delta", 10)
            .unwrap()
            .0
            .len(),
        1
    );
}

#[test]
fn append_message_content_edge_cases() {
    let store = mem_store();
    let conv = Conversation::new("Append Edges");
    store.create_conversation(&conv).unwrap();

    let msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "",
        MessageStatus::Streaming,
    );
    store.insert_message(&msg).unwrap();

    // Empty deltas are a no-op and preserve reasoning = None.
    store.append_message_content(msg.id, "", None).unwrap();
    store.append_message_content(msg.id, "", Some("")).unwrap();
    let loaded = store.get_message(msg.id).unwrap();
    assert_eq!(loaded.content, "");
    assert_eq!(loaded.reasoning, None);

    // Content-only delta preserves reasoning = None.
    store
        .append_message_content(msg.id, "hello ", None)
        .unwrap();
    let loaded = store.get_message(msg.id).unwrap();
    assert_eq!(loaded.content, "hello ");
    assert_eq!(loaded.reasoning, None);

    // Reasoning-only delta initializes reasoning without modifying content.
    store
        .append_message_content(msg.id, "", Some("step 1"))
        .unwrap();
    store
        .append_message_content(msg.id, "", Some(" -> step 2"))
        .unwrap();
    let loaded = store.get_message(msg.id).unwrap();
    assert_eq!(loaded.content, "hello ");
    assert_eq!(loaded.reasoning.as_deref(), Some("step 1 -> step 2"));

    // Missing message ID returns NotFound for non-empty delta.
    let err = store
        .append_message_content(MessageId::new(), "orphan", None)
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }));
}
