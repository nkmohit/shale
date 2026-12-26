//! Persistence for bounded, redacted per-message provider request snapshots.

use rusqlite::{OptionalExtension, params};
use shale_core::{
    ConversationId, MAX_REQUEST_SNAPSHOT_BYTES, MAX_STORED_REQUEST_SNAPSHOT_TOTAL_BYTES,
    MAX_STORED_REQUEST_SNAPSHOTS, MessageId, MessageRequestSnapshot,
};

use crate::db::Store;
use crate::error::StoreResult;

use super::{parse_id, to_micros};

impl Store {
    /// Sanitizes, bounds, and persists the outgoing provider request snapshot for `message_id`.
    ///
    /// Enforces both [`MAX_STORED_REQUEST_SNAPSHOTS`] and
    /// [`MAX_STORED_REQUEST_SNAPSHOT_TOTAL_BYTES`] by evicting oldest snapshots inside the same
    /// transaction while always keeping the newly saved row.
    pub fn save_message_request_snapshot(
        &self,
        message_id: MessageId,
        conversation_id: ConversationId,
        snapshot: &MessageRequestSnapshot,
    ) -> StoreResult<()> {
        let mut sanitized = snapshot.clone();
        sanitized.sanitize_and_bound();
        let payload_json = serde_json::to_string(&sanitized)?;
        let payload_bytes = payload_json.len();
        debug_assert!(payload_bytes <= MAX_REQUEST_SNAPSHOT_BYTES);
        let captured_at = to_micros(sanitized.captured_at);
        let msg_key = message_id.to_string();
        let conv_key = conversation_id.to_string();

        self.with_tx(|tx| {
            tx.prepare_cached(
                "INSERT INTO message_request_snapshots
                     (message_id, conversation_id, payload_json, payload_bytes, captured_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(message_id) DO UPDATE SET
                     conversation_id = excluded.conversation_id,
                     payload_json = excluded.payload_json,
                     payload_bytes = excluded.payload_bytes,
                     captured_at = excluded.captured_at",
            )?
            .execute(params![
                msg_key,
                conv_key,
                payload_json,
                i64::try_from(payload_bytes).unwrap_or(i64::MAX),
                captured_at,
            ])?;

            prune_request_snapshots_tx(
                tx,
                &msg_key,
                MAX_STORED_REQUEST_SNAPSHOTS,
                MAX_STORED_REQUEST_SNAPSHOT_TOTAL_BYTES,
            )?;
            Ok(())
        })
    }

    /// Loads the sanitized request snapshot for `message_id` inside `conversation_id`, or `Ok(None)`
    /// for historical messages created before request capture existed or evicted by retention caps.
    ///
    /// A corrupt snapshot row is treated as unavailable rather than preventing inspection of the
    /// message's token/cost/latency metrics; the parse error category is logged without quoting text.
    pub fn get_message_request_snapshot(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> StoreResult<Option<MessageRequestSnapshot>> {
        let payload: Option<String> = self.with_read_conn(|conn| {
            let row = conn
                .prepare_cached(
                    "SELECT payload_json FROM message_request_snapshots
                     WHERE message_id = ?1 AND conversation_id = ?2",
                )?
                .query_row(
                    params![message_id.to_string(), conversation_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(row)
        })?;
        let Some(payload_json) = payload else {
            return Ok(None);
        };
        match serde_json::from_str::<MessageRequestSnapshot>(&payload_json) {
            Ok(mut snapshot) => {
                snapshot.sanitize_and_bound();
                Ok(Some(snapshot))
            }
            Err(err) => {
                tracing::warn!(
                    message_id = %message_id,
                    category = ?err.classify(),
                    "left out unreadable message request snapshot"
                );
                Ok(None)
            }
        }
    }
}

/// Validates one row of `message_request_snapshots` during database salvage.
pub(super) fn validate_request_snapshot_row(r: &rusqlite::Row<'_>) -> StoreResult<()> {
    parse_id::<MessageId>("request snapshot message", &r.get::<_, String>(0)?)?;
    parse_id::<ConversationId>("request snapshot conversation", &r.get::<_, String>(1)?)?;
    r.get::<_, String>(2)?;
    r.get::<_, i64>(3)?;
    r.get::<_, i64>(4)?;
    Ok(())
}

/// Deletes oldest snapshots until both row-count and total-byte ceilings hold,
/// never evicting `keep_message_id`.
fn prune_request_snapshots_tx(
    tx: &rusqlite::Connection,
    keep_message_id: &str,
    max_rows: usize,
    max_total_bytes: usize,
) -> StoreResult<()> {
    let max_rows_i64 = i64::try_from(max_rows).unwrap_or(i64::MAX);
    let max_bytes_i64 = i64::try_from(max_total_bytes).unwrap_or(i64::MAX);

    let count: i64 = tx.query_row("SELECT COUNT(*) FROM message_request_snapshots", [], |r| {
        r.get(0)
    })?;
    if count > max_rows_i64 {
        let excess = count - max_rows_i64;
        tx.execute(
            "DELETE FROM message_request_snapshots
             WHERE message_id IN (
                 SELECT message_id FROM message_request_snapshots
                 WHERE message_id != ?1
                 ORDER BY captured_at ASC, message_id ASC
                 LIMIT ?2
             )",
            params![keep_message_id, excess],
        )?;
    }

    let mut total_bytes: i64 = tx.query_row(
        "SELECT COALESCE(SUM(payload_bytes), 0) FROM message_request_snapshots",
        [],
        |r| r.get(0),
    )?;
    while total_bytes > max_bytes_i64 {
        let victim: Option<(String, i64)> = tx
            .prepare_cached(
                "SELECT message_id, payload_bytes FROM message_request_snapshots
                 WHERE message_id != ?1
                 ORDER BY captured_at ASC, message_id ASC
                 LIMIT 1",
            )?
            .query_row(params![keep_message_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((victim_id, victim_bytes)) = victim else {
            break;
        };
        tx.execute(
            "DELETE FROM message_request_snapshots WHERE message_id = ?1",
            params![victim_id],
        )?;
        total_bytes = total_bytes.saturating_sub(victim_bytes);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use shale_core::{
        ModelParams, ProviderKind, RequestMessageSnapshot, RequestRoundSnapshot, Role,
    };

    use super::*;

    #[test]
    fn prune_enforces_row_and_byte_caps_while_keeping_newest() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE message_request_snapshots (
                 message_id      TEXT PRIMARY KEY NOT NULL,
                 conversation_id TEXT NOT NULL,
                 payload_json    TEXT NOT NULL,
                 payload_bytes   INTEGER NOT NULL,
                 captured_at     INTEGER NOT NULL
             );
             CREATE INDEX idx_message_request_snapshots_captured
                 ON message_request_snapshots(captured_at, message_id);",
        )
        .expect("create table");
        let base = Utc::now();
        let ids: Vec<String> = (0..5).map(|i| format!("msg-{i}")).collect();
        for (i, id) in ids.iter().enumerate() {
            conn.execute(
                "INSERT INTO message_request_snapshots
                     (message_id, conversation_id, payload_json, payload_bytes, captured_at)
                 VALUES (?1, 'conv', '{}', 100, ?2)",
                params![id, to_micros(base + Duration::seconds(i as i64))],
            )
            .expect("insert");
        }
        prune_request_snapshots_tx(&conn, &ids[4], 3, 250).expect("prune");
        let remaining: Vec<String> = conn
            .prepare("SELECT message_id FROM message_request_snapshots ORDER BY captured_at ASC")
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect");
        assert_eq!(remaining, vec!["msg-3", "msg-4"]);

        let _ = MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-5".into(),
            params: ModelParams::default(),
            system_prompt: None,
            native_web_search: false,
            supports_vision: false,
            image_output: None,
            discovered_max_output_tokens: None,
            num_ctx: None,
            tools_rejected: false,
            captured_at: base,
            rounds: vec![RequestRoundSnapshot {
                round_index: 0,
                messages: vec![RequestMessageSnapshot {
                    role: Role::User,
                    content: "hi".into(),
                    reasoning: None,
                    attachments: Vec::new(),
                    tool_calls: Vec::new(),
                    truncated: false,
                }],
                omitted_messages: 0,
                tools: Vec::new(),
                omitted_tools: 0,
                replay_state_entries: 0,
                truncated: false,
            }],
            omitted_rounds: 0,
            truncated: false,
        };
    }

    #[test]
    fn store_round_trip_redacts_secrets_cascades_and_falls_back() {
        use crate::MemorySecretStore;
        use shale_core::{Conversation, Message, MessageStatus};
        use std::sync::Arc;

        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
        let conv = Conversation::new("Snapshot test");
        let conv_id = conv.id;
        store.create_conversation(&conv).expect("create conv");
        let user = Message::user(conv_id, None, "Hello");
        let reply = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "Hi",
            MessageStatus::Complete,
        );
        let legacy = Message::assistant(
            conv_id,
            Some(reply.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "Older",
            MessageStatus::Complete,
        );
        store.insert_turn(&user, &reply).expect("insert turn");
        store.insert_message(&legacy).expect("insert legacy");

        // Historical message sent before request capture existed returns None.
        assert_eq!(
            store
                .get_message_request_snapshot(conv_id, legacy.id)
                .expect("query legacy"),
            None
        );

        let snap = MessageRequestSnapshot {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-4-6".into(),
            params: ModelParams {
                temperature: Some(0.2),
                system_prompt: Some("Prompt with sk-ant-api03-abcdefghijklmnop".into()),
                ..ModelParams::default()
            },
            system_prompt: Some("Authorization: Bearer rawsecret123456".into()),
            native_web_search: false,
            supports_vision: true,
            image_output: Some(false),
            discovered_max_output_tokens: Some(8192),
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: vec![RequestRoundSnapshot {
                round_index: 0,
                messages: vec![RequestMessageSnapshot {
                    role: Role::User,
                    content: "Use x-api-key: super-secret-hdr".into(),
                    reasoning: None,
                    attachments: Vec::new(),
                    tool_calls: Vec::new(),
                    truncated: false,
                }],
                omitted_messages: 0,
                tools: Vec::new(),
                omitted_tools: 0,
                replay_state_entries: 0,
                truncated: false,
            }],
            omitted_rounds: 0,
            truncated: false,
        };
        store
            .save_message_request_snapshot(reply.id, conv_id, &snap)
            .expect("save snapshot");

        let loaded = store
            .get_message_request_snapshot(conv_id, reply.id)
            .expect("load snapshot")
            .expect("snapshot exists");
        let serialized = serde_json::to_string(&loaded).expect("serialize");
        assert!(!serialized.contains("sk-ant-api03-abcdefghijklmnop"));
        assert!(!serialized.contains("rawsecret123456"));
        assert!(!serialized.contains("super-secret-hdr"));
        assert!(serialized.contains("[REDACTED"));

        // Corrupt JSON payload degrades gracefully to None instead of failing.
        store
            .with_tx(|tx| {
                tx.execute(
                    "UPDATE message_request_snapshots SET payload_json = '{bad json' WHERE message_id = ?1",
                    params![reply.id.to_string()],
                )?;
                Ok(())
            })
            .expect("corrupt row");
        assert_eq!(
            store
                .get_message_request_snapshot(conv_id, reply.id)
                .expect("load corrupt"),
            None
        );

        // Deleting the message cascades away its snapshot.
        store
            .save_message_request_snapshot(reply.id, conv_id, &snap)
            .expect("re-save snapshot");
        store
            .delete_message_subtree(reply.id, Some(user.id), None, None)
            .expect("delete subtree");
        let remaining: i64 = store
            .with_read_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM message_request_snapshots WHERE message_id = ?1",
                    params![reply.id.to_string()],
                    |r| r.get(0),
                )?)
            })
            .expect("count");
        assert_eq!(remaining, 0);
    }
}
