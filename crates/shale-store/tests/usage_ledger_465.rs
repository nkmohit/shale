//! Regression tests for issue #465: spend must survive deleting the chat or
//! Arena session it came from, must never be counted twice, and must not keep
//! anything that identifies the deleted content.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{Connection, params};
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationTree, CostPeriod, Message, MessageStatus,
    ModelParams, ProviderKind, TokenUsage, UsageRecord, UsageSource,
};
use shale_store::{ImportOptions, MemorySecretStore, Store, export_conversation_json, migrations};
use tempfile::tempdir;

const USAGE: TokenUsage = TokenUsage {
    input_tokens: 1_000_000,
    output_tokens: 0,
    reasoning_tokens: 0,
    cached_tokens: 0,
    cache_creation_tokens: 0,
    provider_cost_usd: None,
};

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

/// One finished gpt-4o turn ($2.50) in a conversation titled "SECRET-TITLE".
fn chat_tree() -> ConversationTree {
    let conv = Conversation::new("SECRET-TITLE");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user = tree
        .insert_message(Message::user(conv_id, None, "SECRET-PROMPT"))
        .unwrap();
    let mut reply = Message::assistant(
        conv_id,
        Some(user),
        ProviderKind::OpenAi,
        "gpt-4o",
        "SECRET-REPLY",
        MessageStatus::Complete,
    );
    reply.usage = Some(USAGE);
    tree.insert_message(reply).unwrap();
    tree
}

fn arena_session() -> ArenaSession {
    let mut priced = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
    priced.content = "SECRET-ARENA".into();
    priced.status = MessageStatus::Complete;
    priced.usage = Some(USAGE);
    priced.cost_usd = Some(1.25);
    let failed = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
    ArenaSession::new("SECRET-ARENA-PROMPT", vec![failed, priced]).unwrap()
}

fn assert_spend(store: &Store, requests: u64, cost_usd: f64) {
    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, requests);
    assert!(
        (summary.total_cost_usd - cost_usd).abs() < 1e-9,
        "expected ${cost_usd}, got ${}",
        summary.total_cost_usd
    );
}

#[test]
fn ledger_keeps_no_text_or_identifiers_after_deletion() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("ledger.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let tree = chat_tree();
    let session = arena_session();
    store.save_tree(&tree).unwrap();
    store.save_arena_session(&session).unwrap();
    assert!(store.delete_conversation(tree.conversation().id).unwrap());
    assert!(store.delete_arena_session(session.id).unwrap());
    assert_spend(&store, 2, 3.75);

    let conn = Connection::open(&db_path).unwrap();
    let mut stmt = conn.prepare("SELECT * FROM usage_ledger").unwrap();
    // An exact list, so that adding a column forces a decision about privacy.
    assert_eq!(
        stmt.column_names().collect::<Vec<_>>(),
        [
            "id",
            "source",
            "provider_id",
            "model_id",
            "occurred_at",
            "input_tokens",
            "output_tokens",
            "reasoning_tokens",
            "cached_tokens",
            "cache_creation_tokens",
            "cost_usd",
            "request_count",
            "generated_images",
            "pricing_json",
        ]
    );
    let texts: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let row = |source: &str| (source.into(), "open_ai".into(), "gpt-4o".into());
    assert_eq!(texts, [row("chat"), row("arena")]);
}

#[test]
fn repeated_writes_of_one_request_are_counted_once() {
    let store = mem_store();
    let tree = chat_tree();
    store.save_tree(&tree).unwrap();
    let mut reply = tree
        .all_messages()
        .find(|m| m.usage.is_some())
        .unwrap()
        .clone();

    store.update_message(&reply).unwrap();
    assert_spend(&store, 1, 2.5);

    // A corrected total replaces the earlier one instead of adding to it.
    reply.usage = Some(TokenUsage {
        input_tokens: 2_000_000,
        ..USAGE
    });
    store.update_message(&reply).unwrap();
    assert_spend(&store, 1, 5.0);

    // Clearing displayed usage does not refund it.
    store.update_message_usage(reply.id, None).unwrap();
    assert_spend(&store, 1, 5.0);

    // Arena sessions are saved again per finished column and on winner picks.
    let mut session = arena_session();
    store.save_arena_session(&session).unwrap();
    session.columns[0].usage = Some(USAGE);
    session.columns[0].cost_usd = Some(0.5);
    store.save_arena_session(&session).unwrap();
    session.pick_winner(1).unwrap();
    store.save_arena_session(&session).unwrap();
    assert_spend(&store, 3, 6.75);
}

#[test]
fn usage_added_when_a_streamed_message_finishes_is_recorded() {
    let store = mem_store();
    let conv = Conversation::new("Streaming");
    store.create_conversation(&conv).unwrap();
    let mut reply = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "",
        MessageStatus::Streaming,
    );
    store.insert_message(&reply).unwrap();
    assert_spend(&store, 0, 0.0);
    reply.status = MessageStatus::Complete;
    reply.usage = Some(USAGE);
    store.update_message(&reply).unwrap();
    assert_spend(&store, 1, 2.5);
}

#[test]
fn reimporting_a_deleted_chat_does_not_count_it_again() {
    let store = mem_store();
    let tree = chat_tree();
    store.save_tree(&tree).unwrap();
    let exported = export_conversation_json(&tree).unwrap();

    for _ in 0..2 {
        for id in tree.conversation().id.known_forms() {
            store.delete_conversation(id).unwrap();
        }
        let report = store
            .import_auto(exported.as_bytes(), ImportOptions::default())
            .unwrap();
        assert_eq!(report.conversations_imported, 1);
        assert_spend(&store, 1, 2.5);
    }
}

#[test]
fn imported_usage_is_shown_but_never_counted() {
    let store = mem_store();
    let tree = chat_tree();
    let exported = export_conversation_json(&tree).unwrap();
    store
        .import_auto(exported.as_bytes(), ImportOptions::default())
        .unwrap();

    let conv_id = tree.conversation().id.to_foreign();
    let imported = store.load_tree(conv_id).unwrap();
    let reply = imported.all_messages().find(|m| m.usage.is_some()).unwrap();
    assert_eq!(reply.usage, Some(USAGE));
    assert_spend(&store, 0, 0.0);

    // Saving the message again or deleting the chat does not add it either.
    store.update_message(reply).unwrap();
    assert_spend(&store, 0, 0.0);
    store.delete_conversation(conv_id).unwrap();
    assert_spend(&store, 0, 0.0);
}

#[test]
fn reimporting_a_promoted_quick_ask_does_not_count_it_again() {
    let store = mem_store();
    store
        .record_usage(&UsageRecord {
            source: UsageSource::QuickAsk,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            occurred_at: Utc::now(),
            usage: USAGE,
            generated_images: 0,
            cost_usd: None,
            pricing: None,
        })
        .unwrap();
    let tree = chat_tree();
    store.save_tree_with_counted_usage(&tree, None).unwrap();
    let exported = export_conversation_json(&tree).unwrap();

    for _ in 0..2 {
        store.delete_conversation(tree.conversation().id).unwrap();
        store
            .import_auto(exported.as_bytes(), ImportOptions::default())
            .unwrap();
        assert_spend(&store, 1, 2.5);
    }
}

#[test]
fn absurd_token_counts_saturate_instead_of_breaking_totals() {
    let store = mem_store();
    let absurd = TokenUsage {
        input_tokens: u64::MAX,
        output_tokens: u64::MAX,
        reasoning_tokens: u64::MAX,
        cached_tokens: u64::MAX,
        cache_creation_tokens: u64::MAX,
        provider_cost_usd: None,
    };
    // Stored counts are capped at `i64::MAX`, so three rows exceed `u64::MAX`.
    for usage in [absurd, absurd, absurd, USAGE] {
        store
            .record_usage(&UsageRecord {
                source: UsageSource::Chat,
                provider_kind: ProviderKind::OpenAi,
                model_id: "gpt-4o".into(),
                occurred_at: Utc::now(),
                usage,
                generated_images: 0,
                cost_usd: None,
                pricing: None,
            })
            .unwrap();
    }
    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 4);
    assert_eq!(summary.total_usage, absurd);
    assert!(summary.total_cost_usd.is_finite() && summary.total_cost_usd > 0.0);
}

#[test]
fn promoted_quick_ask_shows_usage_without_counting_it_twice() {
    let store = mem_store();
    store
        .record_usage(&UsageRecord {
            source: UsageSource::QuickAsk,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            occurred_at: Utc::now(),
            usage: USAGE,
            generated_images: 0,
            cost_usd: None,
            pricing: None,
        })
        .unwrap();
    assert_spend(&store, 1, 2.5);

    let tree = chat_tree();
    store.save_tree_with_counted_usage(&tree, None).unwrap();
    let reloaded = store.load_tree(tree.conversation().id).unwrap();
    let reply = reloaded.all_messages().find(|m| m.usage.is_some()).unwrap();
    assert_eq!(reply.usage, Some(USAGE));
    store.update_message(reply).unwrap();
    assert_spend(&store, 1, 2.5);
}

#[test]
fn v10_migration_seeds_the_ledger_from_messages_and_arena_sessions() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("pre-v10.db");
    let tree = chat_tree();
    let conv_id = tree.conversation().id;
    let reply = tree.all_messages().find(|m| m.usage.is_some()).unwrap();
    let mut session = arena_session();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL,
                applied_at INTEGER NOT NULL);",
        )
        .unwrap();
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version <= 8) {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at) VALUES (?1, 'c', 1, 1)",
            params![conv_id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, model_id, provider_id,
                 usage_json, usage_input_tokens, usage_output_tokens, status_json, created_at)
             VALUES (?1, ?2, 'assistant', 'hi', 'gpt-4o', 'open_ai', ?3, 1000000, 0,
                 '{\"status\":\"complete\"}', ?4)",
            params![
                reply.id.to_string(),
                conv_id.to_string(),
                serde_json::to_string(&USAGE).unwrap(),
                reply.created_at.timestamp_micros(),
            ],
        )
        .unwrap();
        let insert_arena = |id: String, columns: String| {
            conn.execute(
                "INSERT INTO arena_sessions (id, prompt, columns_json, created_at)
                 VALUES (?1, 'p', ?2, ?3)",
                params![id, columns, session.created_at.timestamp_micros()],
            )
            .unwrap();
        };
        insert_arena(
            session.id.to_string(),
            serde_json::to_string(&session.columns).unwrap(),
        );
        // A damaged row must not block the upgrade.
        insert_arena("damaged".into(), "not json".into());
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_spend(&store, 2, 3.75);

    // Seeded rows are linked, so later saves correct them rather than add more.
    store.update_message(reply).unwrap();
    session.columns[0].usage = Some(USAGE);
    session.columns[0].cost_usd = Some(0.5);
    store.save_arena_session(&session).unwrap();
    assert_spend(&store, 3, 4.25);

    assert!(store.delete_conversation(conv_id).unwrap());
    assert!(store.delete_arena_session(session.id).unwrap());
    assert_spend(&store, 3, 4.25);
}

/// Gemini 2.5 Pro input goes from $1.25 to $0.75 per million tokens on 2026-12-01.
/// Each entry keeps the rate of its own date, also once its chat is gone, and a
/// recorded cost is never priced again.
#[test]
fn spend_across_a_price_change_is_the_same_after_deleting_the_chat() {
    const MODEL: &str = "gemini-2.5-pro";
    let store = mem_store();
    let change = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let before = change - Duration::microseconds(1);

    let conv = Conversation::new("Around the price change");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut parent = None;
    for created_at in [before, change] {
        let mut reply = Message::assistant(
            conv_id,
            parent,
            ProviderKind::Google,
            MODEL,
            "reply",
            MessageStatus::Complete,
        );
        reply.created_at = created_at;
        reply.usage = Some(USAGE);
        parent = Some(tree.insert_message(reply).unwrap());
    }
    store.save_tree(&tree).unwrap();

    // Requests with a recorded cost that matches neither rate.
    for (occurred_at, cost_usd) in [(before, 10.0), (change, 20.0)] {
        store
            .record_usage(&UsageRecord {
                source: UsageSource::QuickAsk,
                provider_kind: ProviderKind::Google,
                model_id: MODEL.into(),
                occurred_at,
                usage: USAGE,
                generated_images: 0,
                cost_usd: Some(cost_usd),
                pricing: None,
            })
            .unwrap();
    }

    let assert_totals = |context: &str| {
        let later = change + Duration::days(9);
        let expected: [(CostPeriod, DateTime<Utc>, u64, f64); 4] = [
            (CostPeriod::ThisMonth, before, 4, 32.50),
            (CostPeriod::ThisMonth, later, 2, 20.75),
            (CostPeriod::Last30Days, later, 4, 32.00),
            (CostPeriod::AllTime, later, 4, 32.00),
        ];
        for (period, now, requests, cost_usd) in expected {
            let summary = store.compute_cost_summary_for_period(period, now).unwrap();
            assert_eq!(summary.by_model.len(), 1, "{context}: {period:?} at {now}");
            assert_eq!(summary.total_requests, requests, "{context}: {period:?}");
            assert!(
                (summary.total_cost_usd - cost_usd).abs() < 1e-9,
                "{context}: {period:?} at {now} is ${}, expected ${cost_usd}",
                summary.total_cost_usd
            );
        }
    };
    assert_totals("with the chat");
    assert!(store.delete_conversation(conv_id).unwrap());
    assert_totals("after deleting the chat");
}
