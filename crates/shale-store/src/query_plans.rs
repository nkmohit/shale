//! Checks that the hot queries of the store use their indexes (#293).
//!
//! The SQL is not repeated here. Each check calls the store method, records the
//! statements that SQLite runs for it, and asks for the plan of exactly those. A
//! query that changes later is therefore checked in its new form.

use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use rusqlite::config::DbConfig;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationTree, Folder, Message, MessageStatus,
    ModelParams, ProviderKind, TokenUsage,
};

use crate::{MemorySecretStore, Store};

const CONVERSATION_BY_ID: &str = "USING INDEX sqlite_autoindex_conversations_1 (id=?)";
const MESSAGE_BY_ID: &str = "SEARCH messages USING INDEX sqlite_autoindex_messages_1 (id=?)";

/// Runs `action` and returns the plan of every statement it executed.
///
/// `store` must be in memory: then all reads and writes share one connection, and
/// that connection has the `shale_fts_text` function that the triggers call.
fn plans_of(store: &Store, action: impl FnOnce(&Store)) -> Vec<String> {
    assert_eq!(
        store.read_pool_size(),
        0,
        "reads must use the traced connection"
    );
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&recorded);
    store
        .with_conn(|conn| {
            Ok(conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(_, sql) = event {
                        sink.lock().unwrap().push(sql.to_owned());
                    }
                }),
            )?)
        })
        .unwrap();
    action(store);
    store
        .with_conn(|conn| {
            conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)?;
            // Without this, a plan leaves out what the triggers of the statement do.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRIGGER_EQP, true)?;
            let mut plan = Vec::new();
            for sql in recorded.lock().unwrap().iter() {
                // SQLite reports the start of a trigger as a comment. The plan of the
                // statement that fired it covers the trigger.
                if sql.starts_with("--") {
                    continue;
                }
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                // Parameters stay unbound, as they are when the store prepares it.
                let mut rows = stmt.raw_query();
                while let Some(row) = rows.next()? {
                    // A step inside a trigger can come without a text.
                    plan.extend(row.get::<_, Option<String>>(3)?);
                }
            }
            Ok(plan)
        })
        .unwrap()
}

/// Tables that a query may read as a whole: `arena_sessions` and `usage_ledger` where the
/// query adds up all of it, and `t`/`ranked`/`matched`/`folder_subtree` (plus SQLite
/// window-function coroutines `(subquery-N)`), the bounded CTEs that search builds itself.
const MAY_BE_READ_WHOLE: [&str; 6] = [
    "t",
    "ranked",
    "matched",
    "folder_subtree",
    "arena_sessions",
    "usage_ledger",
];

/// Checks that `action` reads no other table as a whole, and that each of `expected` is part
/// of its plan.
fn check(store: &Store, name: &str, expected: &[&str], action: impl FnOnce(&Store)) -> Vec<String> {
    let plan = plans_of(store, action);
    for line in &plan {
        let whole_table = line.strip_prefix("SCAN ").is_some_and(|rest| {
            let table = rest.split_whitespace().next().unwrap_or_default();
            !MAY_BE_READ_WHOLE.contains(&table)
                && !table.starts_with("(subquery-")
                && !rest.contains(" USING ")
                && !rest.contains(" VIRTUAL TABLE ")
        });
        assert!(!whole_table, "{name} reads a whole table: {plan:#?}");
    }
    for step in expected {
        assert!(
            plan.iter().any(|line| line.contains(step)),
            "{name} must have the step `{step}`: {plan:#?}"
        );
    }
    plan
}

fn assert_reads_in_order(name: &str, plan: &[String]) {
    assert!(
        !plan.iter().any(|line| line.contains("TEMP B-TREE")),
        "{name} must read its rows in index order: {plan:#?}"
    );
}

/// A store with one conversation, and that conversation with its question and answer.
fn seeded_store() -> (Store, Conversation, Message, Message) {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conversation = Conversation::new("Query plans");
    store.create_conversation(&conversation).unwrap();
    let question = Message::user(conversation.id, None, "Which index?");
    store.insert_message(&question).unwrap();
    let mut answer = Message::assistant(
        conversation.id,
        Some(question.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "That one.",
        MessageStatus::Streaming,
    );
    answer.usage = Some(TokenUsage {
        input_tokens: 10,
        output_tokens: 5,
        ..TokenUsage::default()
    });
    store.insert_message(&answer).unwrap();
    (store, conversation, question, answer)
}

#[test]
fn reads_use_their_indexes() {
    let (store, conversation, question, _) = seeded_store();
    let folder = Folder::new("Work", 0);
    store.create_folder(&folder).unwrap();

    let plan = check(
        &store,
        "load_tree",
        &[
            CONVERSATION_BY_ID,
            "SEARCH messages USING INDEX idx_messages_conversation (conversation_id=?)",
        ],
        |s| drop(s.load_tree(conversation.id).unwrap()),
    );
    assert_reads_in_order("load_tree", &plan);

    let plan = check(
        &store,
        "list_conversations",
        &["SCAN c USING INDEX idx_conversations_list"],
        |s| drop(s.list_conversations().unwrap()),
    );
    // Only conversations with the same `pinned` and `updated_at` are sorted, by id.
    assert!(
        !plan
            .iter()
            .any(|line| line == "USE TEMP B-TREE FOR ORDER BY"),
        "list_conversations must not sort all rows: {plan:#?}"
    );

    for filter in [None, Some(folder.id)] {
        check(
            &store,
            "list_conversations_in_folder",
            &["SEARCH c USING INDEX idx_conversations_folder (folder_id=?)"],
            |s| drop(s.list_conversations_in_folder(filter).unwrap()),
        );
    }
    let active_plan = check(
        &store,
        "list_active_conversations",
        &["SEARCH c USING INDEX idx_conversations_archived (archived=?)"],
        |s| drop(s.list_active_conversations().unwrap()),
    );
    assert!(
        !active_plan
            .iter()
            .any(|line| line == "USE TEMP B-TREE FOR ORDER BY"),
        "list_active_conversations must not sort all rows: {active_plan:#?}"
    );
    let archived_plan = check(
        &store,
        "list_archived_conversations",
        &["SEARCH c USING INDEX idx_conversations_archived (archived=?)"],
        |s| drop(s.list_archived_conversations().unwrap()),
    );
    assert!(
        !archived_plan
            .iter()
            .any(|line| line == "USE TEMP B-TREE FOR ORDER BY"),
        "list_archived_conversations must not sort all rows: {archived_plan:#?}"
    );
    store.add_conversation_tag(conversation.id, "rust").unwrap();
    check(
        &store,
        "list_conversations_by_tag",
        &[
            "SEARCH ct USING COVERING INDEX idx_conversation_tags_tag (tag=?)",
            CONVERSATION_BY_ID,
        ],
        |s| assert_eq!(s.list_conversations_by_tag("rust").unwrap().len(), 1),
    );
    check(
        &store,
        "get_conversation_summary",
        &[CONVERSATION_BY_ID],
        |s| drop(s.get_conversation_summary(conversation.id).unwrap()),
    );
    check(&store, "get_message", &[MESSAGE_BY_ID], |s| {
        drop(s.get_message(question.id).unwrap());
    });
    check(
        &store,
        "search_messages",
        &[
            "SEARCH m USING INTEGER PRIMARY KEY (rowid=?)",
            CONVERSATION_BY_ID,
        ],
        |s| assert_eq!(s.search_messages("index", 10).unwrap().0.len(), 1),
    );
    for (label, role, has_code, expected_len) in [
        (
            "search_messages_filtered(role)",
            Some(shale_core::Role::User),
            false,
            1,
        ),
        ("search_messages_filtered(has_code)", None, true, 0),
        (
            "search_messages_filtered(role+has_code)",
            Some(shale_core::Role::User),
            true,
            0,
        ),
    ] {
        check(
            &store,
            label,
            &[
                "VIRTUAL TABLE INDEX",
                "SEARCH m USING INTEGER PRIMARY KEY (rowid=?)",
                CONVERSATION_BY_ID,
            ],
            |s| {
                assert_eq!(
                    s.search_messages_filtered("index", 10, role, has_code)
                        .unwrap()
                        .0
                        .len(),
                    expected_len
                );
            },
        );
    }
    for (label, options, expected_len) in [
        (
            "search_messages_page(newest)",
            shale_core::SearchOptions {
                sort: shale_core::SearchSort::Newest,
                ..shale_core::SearchOptions::default()
            },
            1,
        ),
        (
            "search_messages_page(grouped)",
            shale_core::SearchOptions {
                group_by_conversation: true,
                ..shale_core::SearchOptions::default()
            },
            1,
        ),
        (
            "search_messages_page(grouped+role+has_code+newest)",
            shale_core::SearchOptions {
                role: Some(shale_core::Role::User),
                has_code: true,
                sort: shale_core::SearchSort::Newest,
                group_by_conversation: true,
                ..shale_core::SearchOptions::default()
            },
            0,
        ),
        (
            "search_messages_page(conversation_id)",
            shale_core::SearchOptions {
                conversation_id: Some(conversation.id),
                ..shale_core::SearchOptions::default()
            },
            1,
        ),
    ] {
        check(
            &store,
            label,
            &[
                "VIRTUAL TABLE INDEX",
                "SEARCH m USING INTEGER PRIMARY KEY (rowid=?)",
                CONVERSATION_BY_ID,
            ],
            |s| {
                assert_eq!(
                    s.search_messages_page("index", 10, options)
                        .unwrap()
                        .hits
                        .len(),
                    expected_len
                );
            },
        );
    }
    check(
        &store,
        "search_messages_page(offset)",
        &["VIRTUAL TABLE INDEX"],
        |s| {
            assert_eq!(
                s.search_messages_page(
                    "index",
                    10,
                    shale_core::SearchOptions {
                        offset: 1,
                        ..shale_core::SearchOptions::default()
                    },
                )
                .unwrap()
                .hits
                .len(),
                0
            );
        },
    );
    let mut child_folder = Folder::new("Sub", 0);
    child_folder.parent_id = Some(folder.id);
    store.create_folder(&child_folder).unwrap();
    let mut archived_conv = Conversation::new("Archived index");
    archived_conv.folder_id = Some(child_folder.id);
    archived_conv.archived = true;
    store.create_conversation(&archived_conv).unwrap();
    store
        .add_conversation_tag(archived_conv.id, "rust")
        .unwrap();
    store
        .insert_message(&Message::user(archived_conv.id, None, "Which index?"))
        .unwrap();
    store
        .move_conversation_to_folder(conversation.id, Some(child_folder.id))
        .unwrap();

    for (label, options, expected_steps, expected_len) in [
        (
            "search_messages_page(archived=Exclude with archived rows)",
            shale_core::SearchOptions {
                archived: shale_core::SearchArchivedScope::Exclude,
                ..shale_core::SearchOptions::default()
            },
            &[
                "idx_conversations_archived",
                "VIRTUAL TABLE INDEX",
                CONVERSATION_BY_ID,
            ][..],
            1,
        ),
        (
            "search_messages_page(archived=Only)",
            shale_core::SearchOptions {
                archived: shale_core::SearchArchivedScope::Only,
                ..shale_core::SearchOptions::default()
            },
            &[
                "VIRTUAL TABLE INDEX",
                "SEARCH m USING INTEGER PRIMARY KEY (rowid=?)",
                CONVERSATION_BY_ID,
            ][..],
            2, // title + message
        ),
        (
            "search_messages_page(tag)",
            shale_core::SearchOptions {
                archived: shale_core::SearchArchivedScope::Include,
                tag: Some("rust".to_owned()),
                ..shale_core::SearchOptions::default()
            },
            &[
                "VIRTUAL TABLE INDEX",
                "SEARCH ct USING ",
                CONVERSATION_BY_ID,
            ][..],
            3, // 1 archived title + 2 messages
        ),
        (
            "search_messages_page(folder_subtree)",
            shale_core::SearchOptions {
                archived: shale_core::SearchArchivedScope::Include,
                folder_id: Some(folder.id),
                ..shale_core::SearchOptions::default()
            },
            &[
                "VIRTUAL TABLE INDEX",
                "idx_folders_parent",
                CONVERSATION_BY_ID,
            ][..],
            3, // 1 archived title + 2 messages in child_folder under folder
        ),
    ] {
        check(&store, label, expected_steps, |s| {
            assert_eq!(
                s.search_messages_page("index", 10, options)
                    .unwrap()
                    .hits
                    .len(),
                expected_len
            );
        });
    }

    let plan = check(
        &store,
        "list_prompt_templates",
        &["idx_prompt_templates_usage"],
        |s| drop(s.list_prompt_templates().unwrap()),
    );
    assert_reads_in_order("list_prompt_templates", &plan);
}

#[test]
fn cost_queries_use_their_indexes() {
    let (store, ..) = seeded_store();
    let columns = vec![ArenaColumn::new(
        ProviderKind::OpenAi,
        "gpt-4o",
        ModelParams::default(),
    )];
    let session = ArenaSession::new("Compare", columns).unwrap();
    store.save_arena_session(&session).unwrap();

    check(
        &store,
        "compute_cost_summary",
        // All entries count, and reading them in order is faster than through an index.
        &["SCAN usage_ledger"],
        |s| assert_eq!(s.compute_cost_summary().unwrap().total_requests, 1),
    );
    check(
        &store,
        "compute_cost_summary_since",
        &["SEARCH usage_ledger USING INDEX idx_usage_ledger_occurred (occurred_at>?"],
        |s| {
            let since = Some(Utc::now() - Duration::days(1));
            drop(s.compute_cost_summary_since(since).unwrap());
        },
    );
}

#[test]
fn writes_find_their_rows_by_index() {
    let (store, conversation, question, mut answer) = seeded_store();

    let reply = Message::user(conversation.id, Some(answer.id), "Thanks");
    check(
        &store,
        "insert_message",
        // The check of the parent, and the new `updated_at`.
        &[MESSAGE_BY_ID, CONVERSATION_BY_ID],
        |s| {
            s.insert_message(&reply).unwrap();
        },
    );
    let mut copy = ConversationTree::new(Conversation::new("Copy"));
    let first = Message::user(copy.conversation().id, None, "One");
    let second = Message::user(copy.conversation().id, Some(first.id), "Two");
    copy.insert_message(first).unwrap();
    copy.insert_message(second).unwrap();
    check(&store, "save_tree", &[MESSAGE_BY_ID], |s| {
        s.save_tree(&copy).unwrap();
    });

    check(&store, "append_message_content", &[MESSAGE_BY_ID], |s| {
        s.append_message_content(answer.id, " Or not.", None)
            .unwrap();
    });
    check(&store, "update_message_content", &[MESSAGE_BY_ID], |s| {
        s.update_message_content(question.id, "Which one?", None)
            .unwrap();
    });
    let in_progress = "INDEX idx_messages_in_progress (status=?";
    check(
        &store,
        "recover_interrupted_messages_up_to",
        &[in_progress],
        |s| {
            let newest = s.max_message_seq().unwrap();
            assert_eq!(s.recover_interrupted_messages_up_to(newest).unwrap(), 1);
        },
    );
    check(
        &store,
        "recover_interrupted_messages",
        &[in_progress],
        |s| assert_eq!(s.recover_interrupted_messages().unwrap(), 0),
    );
    check(&store, "update_message_status", &[MESSAGE_BY_ID], |s| {
        s.update_message_status(answer.id, &MessageStatus::Complete)
            .unwrap();
    });
    answer.status = MessageStatus::Complete;
    check(&store, "update_message", &[MESSAGE_BY_ID], |s| {
        s.update_message(&answer).unwrap();
    });
    check(
        &store,
        "rename_conversation",
        &[
            CONVERSATION_BY_ID,
            "SEARCH conversations_fts_keys USING COVERING INDEX sqlite_autoindex_conversations_fts_keys_1 (conversation_id=?)",
        ],
        |s| {
            s.rename_conversation(conversation.id, "Renamed query plans")
                .unwrap();
        },
    );
    check(
        &store,
        "delete_conversation",
        &[
            CONVERSATION_BY_ID,
            "SEARCH messages USING COVERING INDEX idx_messages_conversation (conversation_id=?)",
        ],
        |s| assert!(s.delete_conversation(conversation.id).unwrap()),
    );
}
