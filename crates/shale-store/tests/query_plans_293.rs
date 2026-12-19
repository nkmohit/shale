//! Regression tests for issue #293:
//! - `EXPLAIN QUERY PLAN` confirms every hot `shale-store::repo` query uses
//!   SQLite indexes with no unintended full table scans on `messages` or
//!   `conversations`, and no `TEMP B-TREE` sorts on indexed listings.
//! - Upgrading a pre-v9 database applies migration v9 cleanly and installs the
//!   ordered listing indexes for `conversations` and `arena_sessions`.

use std::sync::Arc;

use chrono::{Duration, Utc};
use rusqlite::{Connection, params};
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationId, Folder, Message, MessageStatus,
    ModelParams, PromptTemplate, ProviderKind, TokenUsage,
};
use shale_store::{MemorySecretStore, Store, migrations};
use tempfile::tempdir;

fn explain_plan(conn: &Connection, sql: &str) -> Vec<String> {
    let query = format!("EXPLAIN QUERY PLAN {sql}");
    conn.prepare(&query)
        .unwrap_or_else(|e| panic!("failed to prepare `{query}`: {e}"))
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap_or_else(|e| panic!("failed to explain `{query}`: {e}"))
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn assert_no_unindexed_table_scan(name: &str, plan: &[String], table: &str) {
    let bare_scan = format!("SCAN {table}");
    for line in plan {
        assert!(
            !(line.contains(&bare_scan)
                && !line.contains("USING INDEX")
                && !line.contains("USING COVERING INDEX")),
            "query `{name}` performed an unindexed full table scan on `{table}`: {plan:?}"
        );
    }
}

fn assert_uses_index(name: &str, plan: &[String], expected_index: &str) {
    assert!(
        plan.iter().any(|line| line.contains(expected_index)),
        "expected query `{name}` to use `{expected_index}`, got: {plan:?}"
    );
}

fn assert_no_temp_btree(name: &str, plan: &[String]) {
    assert!(
        !plan.iter().any(|line| line.contains("USE TEMP B-TREE")),
        "expected query `{name}` to avoid TEMP B-TREE sort, got: {plan:?}"
    );
}

fn seed_representative_db(path: &std::path::Path) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(path, secrets).expect("open store");
    let now = Utc::now();

    let folder_a = Folder::new("Engineering", 0);
    let folder_b = Folder::new("Research", 1);
    store.create_folder(&folder_a).unwrap();
    store.create_folder(&folder_b).unwrap();

    for i in 0..20 {
        let mut conv = Conversation::new(format!("Conversation {i}"));
        conv.folder_id = match i % 3 {
            0 => Some(folder_a.id),
            1 => Some(folder_b.id),
            _ => None,
        };
        conv.pinned = i < 3;
        conv.created_at = now - Duration::hours(i64::from(20 - i));
        conv.updated_at = now - Duration::minutes(i64::from(20 - i));
        store.create_conversation(&conv).unwrap();

        let mut parent = None;
        for j in 0..10 {
            let mut msg = if j % 2 == 0 {
                Message::user(conv.id, parent, format!("User turn {i}-{j}"))
            } else {
                let mut m = Message::assistant(
                    conv.id,
                    parent,
                    ProviderKind::OpenAi,
                    "gpt-4o",
                    format!("Assistant reply {i}-{j}"),
                    if i == 0 && j == 9 {
                        MessageStatus::Streaming
                    } else {
                        MessageStatus::Complete
                    },
                );
                m.usage = Some(TokenUsage {
                    input_tokens: 1000,
                    output_tokens: 500,
                    ..TokenUsage::default()
                });
                m
            };
            msg.created_at = conv.created_at + Duration::seconds(i64::from(j));
            parent = Some(msg.id);
            store.insert_message(&msg).unwrap();
        }
    }

    for i in 0..10 {
        let cols = vec![ArenaColumn::new(
            ProviderKind::OpenAi,
            "gpt-4o",
            ModelParams::default(),
        )];
        let mut session = ArenaSession::new(format!("Arena prompt {i}"), cols).unwrap();
        session.created_at = now - Duration::minutes(i64::from(i));
        store.save_arena_session(&session).unwrap();
    }

    let tpl = PromptTemplate::new("/audit-test", "Audit Test", "Check {{item}}.");
    store.upsert_prompt_template(&tpl).unwrap();
}

#[test]
fn hot_repo_queries_use_indexes_without_unintended_scans_or_sorts() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("query_plans.db");
    seed_representative_db(&db_path);

    let conn = Connection::open(&db_path).unwrap();

    // 1. load_tree: conversation header + ordered messages by conversation_id.
    let plan = explain_plan(
        &conn,
        "SELECT id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf \
         FROM conversations WHERE id = '00000000-0000-0000-0000-000000000001'",
    );
    assert_no_unindexed_table_scan("load_tree.conversation", &plan, "conversations");
    assert_uses_index(
        "load_tree.conversation",
        &plan,
        "sqlite_autoindex_conversations_1",
    );

    let plan = explain_plan(
        &conn,
        "SELECT id, conversation_id, parent_id, role, content, reasoning, model_id, \
         provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json, created_at \
         FROM messages WHERE conversation_id = '00000000-0000-0000-0000-000000000001' ORDER BY created_at ASC",
    );
    assert_no_unindexed_table_scan("load_tree.messages", &plan, "messages");
    assert_uses_index("load_tree.messages", &plan, "idx_messages_conversation");
    assert_no_temp_btree("load_tree.messages", &plan);

    // 2. list_conversations (all, in-folder, unfiled): must use ordered indexes with zero TEMP B-TREE.
    let plan = explain_plan(
        &conn,
        "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id, \
         c.created_at, c.updated_at, c.message_count, c.last_preview \
         FROM conversations c ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
    );
    assert_no_unindexed_table_scan("list_conversations.all", &plan, "c");
    assert_uses_index("list_conversations.all", &plan, "idx_conversations_list");
    assert_no_temp_btree("list_conversations.all", &plan);

    let plan = explain_plan(
        &conn,
        "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id, \
         c.created_at, c.updated_at, c.message_count, c.last_preview \
         FROM conversations c WHERE c.folder_id = '00000000-0000-0000-0000-000000000001' \
         ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
    );
    assert_no_unindexed_table_scan("list_conversations.in_folder", &plan, "c");
    assert_uses_index(
        "list_conversations.in_folder",
        &plan,
        "idx_conversations_folder",
    );
    assert_no_temp_btree("list_conversations.in_folder", &plan);

    let plan = explain_plan(
        &conn,
        "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id, \
         c.created_at, c.updated_at, c.message_count, c.last_preview \
         FROM conversations c WHERE c.folder_id IS NULL \
         ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
    );
    assert_no_unindexed_table_scan("list_conversations.unfiled", &plan, "c");
    assert_uses_index(
        "list_conversations.unfiled",
        &plan,
        "idx_conversations_folder",
    );
    assert_no_temp_btree("list_conversations.unfiled", &plan);

    // 3. get_conversation_summary & get_message: primary/unique key index lookup.
    let plan = explain_plan(
        &conn,
        "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id, \
         c.created_at, c.updated_at, c.message_count, c.last_preview \
         FROM conversations c WHERE c.id = '00000000-0000-0000-0000-000000000001'",
    );
    assert_no_unindexed_table_scan("get_conversation_summary", &plan, "c");
    assert_uses_index(
        "get_conversation_summary",
        &plan,
        "sqlite_autoindex_conversations_1",
    );

    let plan = explain_plan(
        &conn,
        "SELECT id, conversation_id, parent_id, role, content, reasoning, model_id, \
         provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json, created_at \
         FROM messages WHERE id = '00000000-0000-0000-0000-000000000001'",
    );
    assert_no_unindexed_table_scan("get_message", &plan, "messages");
    assert_uses_index("get_message", &plan, "sqlite_autoindex_messages_1");

    // 4. delete_conversation_returning_usage: indexed by conversation_id.
    let plan = explain_plan(
        &conn,
        "SELECT created_at, provider_id, model_id, \
         usage_input_tokens, usage_output_tokens, \
         usage_reasoning_tokens, usage_cached_tokens, usage_cache_creation_tokens \
         FROM messages WHERE conversation_id = '00000000-0000-0000-0000-000000000001' \
         AND usage_input_tokens IS NOT NULL AND provider_id IS NOT NULL AND model_id IS NOT NULL",
    );
    assert_no_unindexed_table_scan("delete_conversation_returning_usage", &plan, "messages");
    assert_uses_index(
        "delete_conversation_returning_usage",
        &plan,
        "idx_messages_conversation",
    );

    // 5. Startup crash recovery: partial covering index `idx_messages_in_progress`.
    let plan = explain_plan(
        &conn,
        "UPDATE messages SET status_json = '{\"status\":\"cancelled\"}', status = 'cancelled' \
         WHERE status IN ('pending', 'streaming')",
    );
    assert_no_unindexed_table_scan("recover_interrupted_messages", &plan, "messages");
    assert_uses_index(
        "recover_interrupted_messages",
        &plan,
        "idx_messages_in_progress",
    );

    let plan = explain_plan(
        &conn,
        "UPDATE messages SET status_json = '{\"status\":\"cancelled\"}', status = 'cancelled' \
         WHERE seq <= 100 AND status IN ('pending', 'streaming')",
    );
    assert_no_unindexed_table_scan("recover_interrupted_messages_up_to", &plan, "messages");
    assert_uses_index(
        "recover_interrupted_messages_up_to",
        &plan,
        "idx_messages_in_progress",
    );

    // 6. Cost analytics: partial usage index on `messages` and created_at index on `arena_sessions`.
    let plan = explain_plan(
        &conn,
        "SELECT provider_id, model_id, COUNT(*), \
         COALESCE(SUM(usage_input_tokens), 0), COALESCE(SUM(usage_output_tokens), 0), \
         COALESCE(SUM(usage_reasoning_tokens), 0), COALESCE(SUM(usage_cached_tokens), 0), \
         COALESCE(SUM(usage_cache_creation_tokens), 0) \
         FROM messages \
         WHERE usage_input_tokens IS NOT NULL AND provider_id IS NOT NULL AND model_id IS NOT NULL \
         AND created_at >= 0 GROUP BY provider_id, model_id",
    );
    assert_no_unindexed_table_scan("compute_cost_summary_since.messages", &plan, "messages");
    assert_uses_index(
        "compute_cost_summary_since.messages",
        &plan,
        "idx_messages_usage_period",
    );

    let plan = explain_plan(
        &conn,
        "SELECT provider_id, model_id, COUNT(*), \
         COALESCE(SUM(usage_input_tokens), 0), COALESCE(SUM(usage_output_tokens), 0), \
         COALESCE(SUM(usage_reasoning_tokens), 0), COALESCE(SUM(usage_cached_tokens), 0), \
         COALESCE(SUM(usage_cache_creation_tokens), 0) \
         FROM messages \
         WHERE usage_input_tokens IS NOT NULL AND provider_id IS NOT NULL AND model_id IS NOT NULL \
         GROUP BY provider_id, model_id",
    );
    assert_no_unindexed_table_scan("compute_cost_summary_all.messages", &plan, "messages");
    assert_uses_index(
        "compute_cost_summary_all.messages",
        &plan,
        "idx_messages_usage_period",
    );

    let plan = explain_plan(
        &conn,
        "SELECT columns_json FROM arena_sessions WHERE created_at >= 0",
    );
    assert_uses_index(
        "compute_cost_summary_since.arena",
        &plan,
        "idx_arena_sessions_created",
    );

    // 7. Arena sessions: load by id and ordered list without TEMP B-TREE.
    let plan = explain_plan(
        &conn,
        "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions \
         WHERE id = '00000000-0000-0000-0000-000000000001'",
    );
    assert_uses_index(
        "load_arena_session",
        &plan,
        "sqlite_autoindex_arena_sessions_1",
    );

    let plan = explain_plan(
        &conn,
        "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions \
         ORDER BY created_at DESC, id LIMIT 20",
    );
    assert_uses_index("list_arena_sessions", &plan, "idx_arena_sessions_created");
    assert_no_temp_btree("list_arena_sessions", &plan);

    // 8. Prompt templates: ordered listing and unique slug lookup.
    let plan = explain_plan(
        &conn,
        "SELECT id, slug, title, description, category, body, tags_json, \
         is_global, is_builtin, use_count, updated_at \
         FROM prompt_templates ORDER BY use_count DESC, slug ASC",
    );
    assert_uses_index("list_prompt_templates", &plan, "idx_prompt_templates_usage");
    assert_no_temp_btree("list_prompt_templates", &plan);

    let plan = explain_plan(
        &conn,
        "SELECT id, slug, title, description, category, body, tags_json, \
         is_global, is_builtin, use_count, updated_at \
         FROM prompt_templates WHERE slug = 'audit-test'",
    );
    assert_uses_index(
        "get_prompt_template",
        &plan,
        "sqlite_autoindex_prompt_templates_2",
    );
}

#[test]
fn v9_migration_upgrades_v8_database_and_eliminates_listing_temp_btrees() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy_v8.db");
    let now = Utc::now().timestamp_micros();

    // Build a genuine schema v8 database using MIGRATIONS[..8].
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
        for m in &migrations::MIGRATIONS[..8] {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![m.version, m.name, now],
            )
            .unwrap();
        }
        assert_eq!(migrations::current_version(&conn).unwrap(), 8);

        conn.execute(
            "INSERT INTO folders (id, name, sort_order) VALUES ('00000000-0000-0000-0000-000000000010', 'Work', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations (id, title, folder_id, pinned, created_at, updated_at)
             VALUES ('00000000-0000-0000-0000-000000000001', 'Legacy v8 Chat', '00000000-0000-0000-0000-000000000010', 1, ?1, ?1)",
            params![now],
        )
        .unwrap();
    }

    // Opening via Store upgrades v8 -> latest (v10), replacing listing indexes
    // and adding the durable title_manually_set column cleanly.
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );
    let listed = store.list_conversations().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Legacy v8 Chat");
    assert!(
        !store
            .is_conversation_title_manually_set(listed[0].id)
            .unwrap(),
        "upgraded legacy conversations default to title_manually_set = 0"
    );

    let conn = Connection::open(&db_path).unwrap();
    let all_plan = explain_plan(
        &conn,
        "SELECT c.id, c.title FROM conversations c ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
    );
    assert_uses_index("v9.list_conversations", &all_plan, "idx_conversations_list");
    assert_no_temp_btree("v9.list_conversations", &all_plan);

    let folder_plan = explain_plan(
        &conn,
        "SELECT c.id, c.title FROM conversations c \
         WHERE c.folder_id = '00000000-0000-0000-0000-000000000010' \
         ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
    );
    assert_uses_index(
        "v9.list_conversations_in_folder",
        &folder_plan,
        "idx_conversations_folder",
    );
    assert_no_temp_btree("v9.list_conversations_in_folder", &folder_plan);
}

#[test]
fn manual_title_flag_persists_durably_and_blocks_auto_rename() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("manual_title.db");
    let conv_existing = Conversation::new("Initial Title");
    let conv_missing_id = ConversationId::new();
    let conv_auto = Conversation::new("New Chat");

    {
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        store.create_conversation(&conv_existing).unwrap();
        store.create_conversation(&conv_auto).unwrap();

        assert!(
            !store
                .is_conversation_title_manually_set(conv_existing.id)
                .unwrap()
        );
        assert!(
            !store
                .is_conversation_title_manually_set(conv_missing_id)
                .unwrap()
        );

        // Manually rename an existing conversation to fallback-looking "New Chat".
        let updated = store
            .upsert_manual_conversation_title(conv_existing.id, "New Chat")
            .unwrap();
        assert_eq!(updated.title, "New Chat");
        assert!(
            store
                .is_conversation_title_manually_set(conv_existing.id)
                .unwrap()
        );

        // Manually rename a not-yet-created conversation ID (upsert creates it marked manual).
        let created = store
            .upsert_manual_conversation_title(conv_missing_id, "New Chat")
            .unwrap();
        assert_eq!(created.id, conv_missing_id);
        assert_eq!(created.title, "New Chat");
        assert!(
            store
                .is_conversation_title_manually_set(conv_missing_id)
                .unwrap()
        );
    }

    // Reopen from disk to prove manual intent survives full process restart.
    let reopened = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert!(
        !reopened
            .auto_rename_conversation_if_not_manual(conv_existing.id, "Derived Title")
            .unwrap()
    );
    assert_eq!(
        reopened.get_conversation(conv_existing.id).unwrap().title,
        "New Chat"
    );

    assert!(
        !reopened
            .auto_rename_conversation_if_not_manual(conv_missing_id, "Derived Title")
            .unwrap()
    );
    assert_eq!(
        reopened.get_conversation(conv_missing_id).unwrap().title,
        "New Chat"
    );

    // Untouched conversation still permits auto-rename.
    assert!(
        reopened
            .auto_rename_conversation_if_not_manual(conv_auto.id, "Rust Borrow Checker")
            .unwrap()
    );
    assert_eq!(
        reopened.get_conversation(conv_auto.id).unwrap().title,
        "Rust Borrow Checker"
    );

    // Verify PK index lookup on the manual-title read query.
    let conn = Connection::open(&db_path).unwrap();
    let plan = explain_plan(
        &conn,
        &format!(
            "SELECT title_manually_set FROM conversations WHERE id = '{}'",
            conv_existing.id
        ),
    );
    assert_uses_index(
        "is_conversation_title_manually_set",
        &plan,
        "sqlite_autoindex_conversations_1",
    );
}
