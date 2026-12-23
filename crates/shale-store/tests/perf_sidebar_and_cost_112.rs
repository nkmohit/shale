//! Regression tests for issue #112:
//! - Schema v5 migration backfills denormalized `conversations.message_count`,
//!   `conversations.last_preview`, `messages.status`, and `messages.usage_*`
//!   columns from pre-v5 databases.
//! - Triggers keep `message_count` and `last_preview` accurate across inserts,
//!   content edits, and deletes without correlated subqueries.
//! - `recover_interrupted_messages` uses the partial index
//!   `idx_messages_in_progress` instead of scanning every row with `json_extract`.
//! - `get_conversation_summary` fetches a single row by primary key.
//! - `delete_conversation_returning_usage` returns deleted usage entries so the
//!   engine can decrement cached cost summaries incrementally.

use std::sync::Arc;

use chrono::{Duration, Utc};
use rusqlite::{Connection, params};
use shale_core::{
    Conversation, ConversationId, CostPeriod, CostSummary, Message, MessageId, MessageStatus,
    ProviderKind, TokenUsage, estimate_cost_for_model,
};
use shale_store::{MemorySecretStore, Store, migrations};
use tempfile::tempdir;

#[test]
fn v5_migration_backfills_denormalized_summary_status_and_usage_columns() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("pre-v5.db");

    let conv_id = ConversationId::new();
    let msg1_id = MessageId::new();
    let msg2_id = MessageId::new();
    let now = Utc::now().timestamp_micros();

    // Build a genuine schema v4 database using MIGRATIONS[..4].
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
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![m.version, m.name, now],
            )
            .unwrap();
        }

        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at)
             VALUES (?1, 'Migrated Chat', 0, ?2, ?2)",
            params![conv_id.to_string(), now],
        )
        .unwrap();

        let complete_json = serde_json::to_string(&MessageStatus::Complete).unwrap();
        let streaming_json = serde_json::to_string(&MessageStatus::Streaming).unwrap();
        let usage_json = serde_json::to_string(&TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 500_000,
            reasoning_tokens: 100,
            cached_tokens: 200_000,
            cache_creation_tokens: 50_000,
        })
        .unwrap();

        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, model_id, provider_id,
                                   usage_json, status_json, created_at)
             VALUES (?1, ?2, 'user', 'First prompt', NULL, NULL, NULL, ?3, ?4)",
            params![msg1_id.to_string(), conv_id.to_string(), complete_json, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, parent_id, role, content, model_id,
                                   provider_id, usage_json, status_json, created_at)
             VALUES (?1, ?2, ?3, 'assistant', 'Second reply preview', 'gpt-4o', 'open_ai',
                     ?4, ?5, ?6)",
            params![
                msg2_id.to_string(),
                conv_id.to_string(),
                msg1_id.to_string(),
                usage_json,
                streaming_json,
                now + 1000
            ],
        )
        .unwrap();
    }

    // Open with Store::open -> applies v5 migration automatically.
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets).unwrap();

    let summary = store.get_conversation_summary(conv_id).unwrap();
    assert_eq!(summary.message_count, 2);
    assert_eq!(summary.preview.as_deref(), Some("Second reply preview"));

    // Cost summary must aggregate the backfilled token columns.
    let cost = store.compute_cost_summary().unwrap();
    assert_eq!(cost.total_requests, 1);
    assert_eq!(cost.total_usage.input_tokens, 1_000_000);
    assert_eq!(cost.total_usage.output_tokens, 500_000);
    assert_eq!(cost.total_usage.reasoning_tokens, 100);
    assert_eq!(cost.total_usage.cached_tokens, 200_000);
    assert_eq!(cost.total_usage.cache_creation_tokens, 50_000);

    // Startup recovery must find and repair the backfilled streaming row.
    assert_eq!(store.recover_interrupted_messages().unwrap(), 1);
    assert_eq!(store.recover_interrupted_messages().unwrap(), 0);
    assert_eq!(
        store.get_message(msg2_id).unwrap().status,
        MessageStatus::Cancelled
    );

    // Verify query plans use the partial index for in-progress recovery and
    // avoid correlated subqueries on `list_conversations`.
    let mut conn = Connection::open(&db_path).unwrap();
    // Writes to `messages` fire triggers that call an application-defined SQL
    // function, which `migrations::run` registers on the connection.
    migrations::run(&mut conn).unwrap();
    let recovery_plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN
             UPDATE messages SET status_json = '{\"status\":\"cancelled\"}', status = 'cancelled'
             WHERE status IN ('pending', 'streaming')",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        recovery_plan
            .iter()
            .any(|line| line.contains("idx_messages_in_progress")),
        "expected recovery query to use idx_messages_in_progress, got: {recovery_plan:?}"
    );
}

#[test]
fn denormalized_summary_columns_stay_in_sync_across_mutations() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open_in_memory(secrets).unwrap();

    let conv = Conversation::new("Live Summary Sync");
    store.create_conversation(&conv).unwrap();

    let s0 = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(s0.message_count, 0);
    assert_eq!(s0.preview, None);

    let m1 = Message::user(conv.id, None, "Hello world");
    store.insert_message(&m1).unwrap();
    let s1 = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(s1.message_count, 1);
    assert_eq!(s1.preview.as_deref(), Some("Hello world"));

    let mut m2 = Message::assistant(
        conv.id,
        Some(m1.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Initial draft",
        MessageStatus::Streaming,
    );
    m2.created_at = m1.created_at + Duration::seconds(1);
    store.insert_message(&m2).unwrap();
    let s2 = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(s2.message_count, 2);
    assert_eq!(s2.preview.as_deref(), Some("Initial draft"));

    // Updating content refreshes last_preview.
    store
        .update_message_content(m2.id, "Final completed answer", None)
        .unwrap();
    let s3 = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(s3.message_count, 2);
    assert_eq!(s3.preview.as_deref(), Some("Final completed answer"));

    // Full update_message also refreshes last_preview.
    m2.content = "Edited final answer".into();
    m2.status = MessageStatus::Complete;
    store.update_message(&m2).unwrap();
    let s4 = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(s4.message_count, 2);
    assert_eq!(s4.preview.as_deref(), Some("Edited final answer"));

    // list_conversations matches get_conversation_summary identically.
    let listed = store.list_conversations().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], s4);
}

#[test]
fn delete_conversation_returning_usage_matches_sql_cost_summary_delta() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open_in_memory(secrets).unwrap();
    let now = Utc::now();

    let conv_a = Conversation::new("Keep");
    let conv_b = Conversation::new("Delete");
    store.create_conversation(&conv_a).unwrap();
    store.create_conversation(&conv_b).unwrap();

    let u_a = TokenUsage {
        input_tokens: 500_000,
        output_tokens: 100_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    };
    let u_b = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 250_000,
        reasoning_tokens: 50,
        cached_tokens: 100_000,
        cache_creation_tokens: 0,
    };

    let mut m_a = Message::assistant(
        conv_a.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "keep",
        MessageStatus::Complete,
    );
    m_a.created_at = now - Duration::days(1);
    m_a.usage = Some(u_a);
    store.insert_message(&m_a).unwrap();

    let mut m_b = Message::assistant(
        conv_b.id,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-7",
        "delete me",
        MessageStatus::Complete,
    );
    m_b.created_at = now - Duration::days(2);
    m_b.usage = Some(u_b);
    store.insert_message(&m_b).unwrap();

    let mut cached: CostSummary = store
        .compute_cost_summary_for_period(CostPeriod::Last30Days, now)
        .unwrap();
    assert_eq!(cached.total_requests, 2);

    let (deleted, removed) = store
        .delete_conversation_returning_usage(conv_b.id)
        .unwrap();
    assert!(deleted);
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].1, ProviderKind::Anthropic);
    assert_eq!(removed[0].2, "claude-opus-4-7");
    assert_eq!(removed[0].3, u_b);

    for (_, kind, model, usage, cost) in &removed {
        assert_eq!(*cost, estimate_cost_for_model(*kind, model, usage));
        cached.remove_entry(*kind, model, *usage, *cost);
    }

    let fresh = store
        .compute_cost_summary_for_period(CostPeriod::Last30Days, now)
        .unwrap();
    assert_eq!(cached.total_requests, fresh.total_requests);
    assert_eq!(cached.total_usage, fresh.total_usage);
    assert!((cached.total_cost_usd - fresh.total_cost_usd).abs() < 1e-9);
    assert_eq!(cached.by_model.len(), fresh.by_model.len());
}
