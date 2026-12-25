//! Tests for issue #656: ratings of replies and their totals per model.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Instant;

use chrono::{Duration, Utc};
use rusqlite::Connection;
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationTree, CostPeriod, Message, MessageId,
    MessageStatus, ModelParams, ModelRatings, ProviderKind, RatedReply, ReplyRating, Thumb,
};
use shale_store::{
    ImportOptions, MemorySecretStore, Store, StoreError, export_conversation_json,
    export_conversation_markdown,
};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

/// A saved chat with one question and one reply per `(provider, model, age in days)`.
fn save_chat(store: &Store, replies: &[(ProviderKind, &str, i64)]) -> (Conversation, Vec<Message>) {
    let conv = Conversation::new("Rated chat");
    let mut tree = ConversationTree::new(conv.clone());
    let mut question = Message::user(conv.id, None, "Which one is better?");
    question.created_at = Utc::now() - Duration::days(400);
    let parent = tree.insert_message(question).unwrap();
    let mut saved = Vec::new();
    for &(provider, model, age_days) in replies {
        let mut reply = Message::assistant(
            conv.id,
            Some(parent),
            provider,
            model,
            "An answer",
            MessageStatus::Complete,
        );
        reply.created_at = Utc::now() - Duration::days(age_days);
        tree.insert_message(reply.clone()).unwrap();
        saved.push(reply);
    }
    store.save_tree(&tree).unwrap();
    (conv, saved)
}

fn target(message: &Message) -> RatedReply {
    RatedReply::Message {
        conversation_id: message.conversation_id,
        message_id: message.id,
    }
}

fn rate(store: &Store, message: &Message, thumb: Thumb) {
    store
        .set_reply_rating(target(message), Some(&ReplyRating::new(thumb, None)))
        .unwrap();
}

fn summary(store: &Store, period: CostPeriod) -> Vec<ModelRatings> {
    store.rating_summary(period, Utc::now()).unwrap()
}

fn ratings(provider_kind: ProviderKind, model_id: &str, up: u64, down: u64) -> ModelRatings {
    ModelRatings {
        provider_kind,
        model_id: model_id.into(),
        up,
        down,
    }
}

#[test]
fn summary_counts_per_provider_and_model_in_the_period_and_forgets_deleted_replies() {
    use ProviderKind::{OpenAi, OpenRouter};
    let store = mem_store();
    let (_, kept) = save_chat(
        &store,
        &[
            (OpenAi, "gpt-4o", 1),
            (OpenAi, "gpt-4o", 2),
            (OpenAi, "gpt-4o", 20),
            (OpenRouter, "gpt-4o", 1),
            (OpenAi, "never-rated", 1),
        ],
    );
    let (deleted_conv, deleted) = save_chat(&store, &[(OpenAi, "gpt-4o", 1), (OpenAi, "gone", 1)]);
    rate(&store, &kept[0], Thumb::Up);
    rate(&store, &kept[1], Thumb::Down);
    rate(&store, &kept[2], Thumb::Up);
    rate(&store, &kept[3], Thumb::Down);
    rate(&store, &deleted[0], Thumb::Up);
    rate(&store, &deleted[1], Thumb::Up);
    assert_eq!(
        summary(&store, CostPeriod::Last7Days),
        [
            ratings(OpenAi, "gpt-4o", 2, 1),
            ratings(OpenAi, "gone", 1, 0),
            ratings(OpenRouter, "gpt-4o", 0, 1),
        ]
    );

    assert!(store.delete_conversation(deleted_conv.id).unwrap());
    assert_eq!(
        summary(&store, CostPeriod::Last7Days),
        [
            ratings(OpenAi, "gpt-4o", 1, 1),
            ratings(OpenRouter, "gpt-4o", 0, 1),
        ]
    );
    assert_eq!(
        summary(&store, CostPeriod::Last30Days)[0],
        ratings(OpenAi, "gpt-4o", 2, 1)
    );
}

/// Deleting single messages is not possible in the app yet, so this goes through SQL.
#[test]
fn deleting_one_message_deletes_only_its_rating() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ratings.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let (conv, replies) = save_chat(
        &store,
        &[
            (ProviderKind::OpenAi, "gpt-4o", 1),
            (ProviderKind::OpenAi, "gpt-4o", 1),
        ],
    );
    rate(&store, &replies[0], Thumb::Up);
    rate(&store, &replies[1], Thumb::Down);

    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn.execute(
        "DELETE FROM messages WHERE id = ?1",
        [replies[1].id.to_string()],
    )
    .unwrap();

    assert_eq!(
        summary(&store, CostPeriod::AllTime),
        [ratings(ProviderKind::OpenAi, "gpt-4o", 1, 0)]
    );
    let tree = store.load_tree(conv.id).unwrap();
    assert_eq!(tree.rating(replies[1].id), None);
    assert!(tree.rating(replies[0].id).is_some());
}

#[test]
fn a_reply_has_one_rating_that_can_be_changed_and_taken_back() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ratings.db");
    let open = || Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let store = open();
    let (conv, replies) = save_chat(&store, &[(ProviderKind::Google, "gemini-2.5-pro", 0)]);
    let reply = &replies[0];
    rate(&store, reply, Thumb::Up);
    let changed = ReplyRating::new(Thumb::Down, Some("Wrong unit"));
    store
        .set_reply_rating(target(reply), Some(&changed))
        .unwrap();

    // Finishing or correcting the message later keeps the rating.
    store.update_message(reply).unwrap();
    drop(store);
    let store = open();
    let tree = store.load_tree(conv.id).unwrap();
    assert_eq!(tree.rating(reply.id), Some(&changed));
    assert_eq!(
        summary(&store, CostPeriod::AllTime),
        [ratings(ProviderKind::Google, "gemini-2.5-pro", 0, 1)]
    );

    store.set_reply_rating(target(reply), None).unwrap();
    store.set_reply_rating(target(reply), None).unwrap();
    assert_eq!(store.load_tree(conv.id).unwrap().rating(reply.id), None);
    assert!(summary(&store, CostPeriod::AllTime).is_empty());
}

#[test]
fn only_finished_replies_can_be_rated() {
    let store = mem_store();
    let (conv, _) = save_chat(&store, &[]);
    let tree = store.load_tree(conv.id).unwrap();
    let question = tree.all_messages().next().unwrap().clone();
    let streaming = Message::assistant(
        conv.id,
        Some(question.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Half an ans",
        MessageStatus::Streaming,
    );
    store.insert_message(&streaming).unwrap();
    let missing = RatedReply::Message {
        conversation_id: conv.id,
        message_id: MessageId::new(),
    };
    for reply in [target(&question), target(&streaming), missing] {
        let result = store.set_reply_rating(reply, Some(&ReplyRating::new(Thumb::Up, None)));
        assert!(matches!(result, Err(StoreError::NotFound { .. })));
    }
    assert!(summary(&store, CostPeriod::AllTime).is_empty());
}

#[test]
fn arena_columns_are_rated_apart_from_the_winner() {
    let store = mem_store();
    let column = |model: &str, status| {
        let mut column = ArenaColumn::new(ProviderKind::OpenAi, model, ModelParams::default());
        column.content = "An answer".into();
        column.status = status;
        column
    };
    let session = ArenaSession::new(
        "Compare",
        vec![
            column("gpt-4o", MessageStatus::Complete),
            column("gpt-4.1", MessageStatus::Complete),
            column("slow", MessageStatus::Streaming),
        ],
    )
    .unwrap();
    store.save_arena_session(&session).unwrap();
    store.set_arena_winner(session.id, 0, false).unwrap();
    assert!(summary(&store, CostPeriod::AllTime).is_empty());

    let reply = |column_index| RatedReply::ArenaColumn {
        session_id: session.id,
        column_index,
    };
    let rating = ReplyRating::new(Thumb::Down, Some("Too long"));
    store.set_reply_rating(reply(0), Some(&rating)).unwrap();
    for column_index in [2, 3] {
        let result = store.set_reply_rating(reply(column_index), Some(&rating));
        assert!(matches!(result, Err(StoreError::NotFound { .. })));
    }

    // Another column that finishes later saves the whole session again.
    store.save_arena_session(&session).unwrap();
    let loaded = store.load_arena_session(session.id).unwrap();
    assert_eq!(loaded.ratings.len(), 1);
    assert_eq!(loaded.ratings.get(&0), Some(&rating));
    let listed = store.list_arena_sessions(5).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].as_ref().unwrap(), &loaded);
    assert_eq!(
        summary(&store, CostPeriod::AllTime),
        [ratings(ProviderKind::OpenAi, "gpt-4o", 0, 1)]
    );

    assert!(store.delete_arena_session(session.id).unwrap());
    assert!(summary(&store, CostPeriod::AllTime).is_empty());
}

#[test]
fn only_the_json_export_holds_ratings_and_forks_and_imports_do_not_copy_them() {
    let store = mem_store();
    let (conv, replies) = save_chat(
        &store,
        &[
            (ProviderKind::OpenAi, "gpt-4o", 1),
            (ProviderKind::OpenAi, "gpt-4o", 0),
        ],
    );
    let rated = &replies[1];
    let rating = ReplyRating::new(Thumb::Down, Some("RATING-NOTE"));
    store
        .set_reply_rating(target(rated), Some(&rating))
        .unwrap();
    let tree = store.load_tree(conv.id).unwrap();

    assert!(!export_conversation_markdown(&tree).contains("RATING-NOTE"));
    let json = export_conversation_json(&tree).unwrap();
    let exported: serde_json::Value = serde_json::from_str(&json).unwrap();
    for message in exported["messages"].as_array().unwrap() {
        let expected = (message["id"] == rated.id.to_string())
            .then(|| serde_json::json!({"thumb": "down", "note": "RATING-NOTE"}));
        assert_eq!(message.get("rating"), expected.as_ref());
    }

    let fork = tree.fork_from(rated.id, "Fork").unwrap();
    store.save_tree(&fork).unwrap();
    let other = mem_store();
    let report = other
        .import_auto(json.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.messages_imported, 3);
    assert_eq!(
        summary(&store, CostPeriod::AllTime),
        [ratings(ProviderKind::OpenAi, "gpt-4o", 0, 1)]
    );
    assert!(summary(&other, CostPeriod::AllTime).is_empty());
}

/// The worst case for 100,000 messages is that every one of them is rated.
#[test]
fn summary_of_100_000_ratings_reads_one_index() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ratings.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let conn = Connection::open(&path).unwrap();
    // The query never reads `messages`, so the rated replies need not exist.
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 99999)
         INSERT INTO reply_ratings (message_id, conversation_id, provider_id, model_id,
             replied_at, rating)
         SELECT 'm' || i, 'c' || (i / 50), 'open_ai', 'model-' || (i % 20), i,
                CASE WHEN i % 4 = 0 THEN -1 ELSE 1 END
         FROM n;",
    )
    .unwrap();

    let started = Instant::now();
    let models = summary(&store, CostPeriod::AllTime);
    println!("summary of 100,000 ratings took {:?}", started.elapsed());
    assert_eq!(models.len(), 20);
    assert_eq!(models.iter().map(ModelRatings::rated).sum::<u64>(), 100_000);

    // A time limit would fail on a busy machine, so this checks how the query runs:
    // one pass over the index, without touching the table or sorting the ratings.
    let plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT provider_id, model_id, SUM(rating > 0)
             FROM reply_ratings WHERE replied_at >= 0 GROUP BY provider_id, model_id",
        )
        .unwrap()
        .query_map([], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        plan,
        ["SCAN reply_ratings USING COVERING INDEX idx_reply_ratings_summary"]
    );
}
