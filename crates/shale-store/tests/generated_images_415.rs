//! Cost summaries for generated images (#415) must not read the stored image data.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::{Connection, params};
use shale_core::{
    ArenaColumn, ArenaSession, Attachment, AttachmentId, AttachmentKind, Conversation, Message,
    MessageStatus, ModelParams, ProviderKind, TokenUsage,
};
use shale_store::{MemorySecretStore, Store, migrations};
use tempfile::tempdir;

const USAGE: TokenUsage = TokenUsage {
    input_tokens: 10,
    output_tokens: 20,
    reasoning_tokens: 0,
    cached_tokens: 0,
    cache_creation_tokens: 0,
    provider_cost_usd: None,
};

fn image() -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: "generated-1.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 3,
        path: None,
        data_base64: Some("AAAA".into()),
        blob_sha256: None,
    }
}

fn arena_session(cost_usd: Option<f64>, attachments: Vec<Attachment>) -> ArenaSession {
    let mut priced = ArenaColumn::new(ProviderKind::OpenAi, "dall-e-3", ModelParams::default());
    priced.usage = Some(USAGE);
    priced.cost_usd = cost_usd;
    priced.attachments = attachments;
    let unfinished = ArenaColumn::new(ProviderKind::OpenAi, "gpt-image-1", ModelParams::default());
    ArenaSession::new("a paper boat", vec![priced, unfinished]).unwrap()
}

#[test]
fn cost_summary_prices_images_without_reading_them() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("images.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    store
        .save_arena_session(&arena_session(None, vec![image(), image()]))
        .unwrap();
    let conversation = Conversation::new("Images");
    store.create_conversation(&conversation).unwrap();
    let mut reply = Message::assistant(
        conversation.id,
        None,
        ProviderKind::OpenAi,
        "dall-e-3",
        "",
        MessageStatus::Complete,
    );
    reply.usage = Some(USAGE);
    reply.attachments = vec![image()];
    store.insert_message(&reply).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.by_model.len(), 1);
    assert_eq!(summary.by_model[0].request_count, 2);
    assert_eq!(summary.by_model[0].unpriced_requests, 0);
    let one_image = reply.estimated_cost_usd().unwrap();
    assert!(one_image > 0.0);
    assert!((summary.by_model[0].cost_usd - 3.0 * one_image).abs() < 1e-9);

    // Make the columns that hold image data unreadable: the summary must not notice.
    let conn = Connection::open(&db_path).unwrap();
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        false,
    )
    .unwrap();
    conn.execute_batch(
        "UPDATE arena_sessions SET columns_json = 'unreadable';
         UPDATE messages SET attachments_json = 'unreadable';",
    )
    .unwrap();
    assert_eq!(store.compute_cost_summary().unwrap(), summary);
}

#[test]
fn upgrade_from_v8_keeps_messages_and_arena_costs() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("v8.db");
    let session = arena_session(Some(0.123_456_789_012_345_67), Vec::new());
    let conversation = Conversation::new("Before images");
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
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        let insert_arena = "INSERT INTO arena_sessions (id, prompt, columns_json, created_at)
                            VALUES (?1, 'a paper boat', ?2, 1)";
        let columns = serde_json::to_string(&session.columns).unwrap();
        conn.execute(insert_arena, params![session.id.to_string(), columns])
            .unwrap();
        // Damaged rows were skipped by cost summaries and must not block the upgrade.
        for (id, damaged) in [("not-json", "{"), ("not-objects", "[1, \"x\"]")] {
            conn.execute(insert_arena, params![id, damaged]).unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at) VALUES (?1, 'Old', 1, 1)",
            params![conversation.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, model_id, provider_id,
                 status_json, created_at, usage_input_tokens, usage_output_tokens,
                 usage_reasoning_tokens, usage_cached_tokens, usage_cache_creation_tokens)
             VALUES (?1, ?2, 'assistant', 'kept', 'gpt-4o', 'open_ai',
                 '{\"status\":\"complete\"}', 1, 10, 20, 0, 0, 0)",
            params![
                shale_core::MessageId::new().to_string(),
                conversation.id.to_string()
            ],
        )
        .unwrap();
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(
        migrations::current_version(&conn).unwrap(),
        migrations::latest_version()
    );
    let (content, images): (String, i64) = conn
        .query_row("SELECT content, generated_images FROM messages", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((content.as_str(), images), ("kept", 0));

    let summary = store.compute_cost_summary().unwrap();
    let find = |model: &str| {
        summary
            .by_model
            .iter()
            .find(|b| b.model_id == model)
            .unwrap()
    };
    assert_eq!(find("gpt-4o").usage, USAGE);
    assert_eq!(find("dall-e-3").usage, USAGE);
    assert_eq!(
        find("dall-e-3").cost_usd,
        session.columns[0].cost_usd.unwrap()
    );
    assert_eq!(
        summary.by_model.len(),
        2,
        "the unfinished column is not billed"
    );
    assert_eq!(
        store.load_arena_session(session.id).unwrap().columns,
        session.columns
    );
}

#[test]
fn an_image_received_before_a_crash_is_kept() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conversation = Conversation::new("Images");
    store.create_conversation(&conversation).unwrap();
    let mut reply = Message::assistant(
        conversation.id,
        None,
        ProviderKind::OpenAi,
        "gpt-image-2",
        "",
        MessageStatus::Streaming,
    );
    store.insert_message(&reply).unwrap();
    reply.attachments.push(image());
    reply.status = MessageStatus::Error("interrupted".into());
    assert!(store.settle_interrupted_message(&reply).unwrap());
    assert_eq!(
        store.get_message(reply.id).unwrap().attachments,
        reply.attachments
    );
}
