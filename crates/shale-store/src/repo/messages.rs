//! Message CRUD, streaming checkpoints, usage updates, and crash recovery.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{
    ConversationId, Message, MessageId, MessageStatus, ProviderKind, ResponseLatency, Role,
    TokenUsage, ToolCallRecord,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::conversations::{DeletedUsageEntry, collect_usage_entries};
use super::{
    bump_updated_at, enum_from_string, enum_to_string, expect_one, from_micros, opt_to_json,
    parse_id, parse_json, parse_opt_id, parse_opt_json, to_micros,
    validate_message_in_conversation, validate_parent_in_conversation,
};

pub(super) const MESSAGE_COLUMNS: &str = "id, conversation_id, parent_id, role, content, reasoning, model_id, \
     provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json, created_at";

/// Collects message `?1` and all of its descendants. `UNION` (not `UNION ALL`) terminates
/// even if a corrupt database contains a parent cycle.
const SUBTREE_CTE: &str = "WITH RECURSIVE subtree(id) AS (
     SELECT id FROM messages WHERE id = ?1
     UNION
     SELECT child.id FROM messages child JOIN subtree ON child.parent_id = subtree.id
 )";

pub(super) struct MessageRow {
    id: String,
    conversation_id: String,
    parent_id: Option<String>,
    role: String,
    content: String,
    reasoning: Option<String>,
    model_id: Option<String>,
    provider_id: Option<String>,
    attachments_json: String,
    tool_calls_json: String,
    usage_json: Option<String>,
    latency_json: Option<String>,
    status_json: String,
    created_at: i64,
}

impl MessageRow {
    pub(super) fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            conversation_id: r.get(1)?,
            parent_id: r.get(2)?,
            role: r.get(3)?,
            content: r.get(4)?,
            reasoning: r.get(5)?,
            model_id: r.get(6)?,
            provider_id: r.get(7)?,
            attachments_json: r.get(8)?,
            tool_calls_json: r.get(9)?,
            usage_json: r.get(10)?,
            latency_json: r.get(11)?,
            status_json: r.get(12)?,
            created_at: r.get(13)?,
        })
    }

    pub(super) fn into_message(self) -> StoreResult<Message> {
        let role = match self.role.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "system" => Role::System,
            "tool" => Role::Tool,
            other => enum_from_string("message role", other)?,
        };
        let attachments = if self.attachments_json == "[]" {
            Vec::new()
        } else {
            parse_json("message attachments", &self.attachments_json)?
        };
        let tool_calls = if self.tool_calls_json == "[]" {
            Vec::new()
        } else {
            parse_json("message tool calls", &self.tool_calls_json)?
        };
        let status = match self.status_json.as_str() {
            r#"{"status":"complete"}"# => MessageStatus::Complete,
            r#"{"status":"pending"}"# => MessageStatus::Pending,
            r#"{"status":"streaming"}"# => MessageStatus::Streaming,
            r#"{"status":"cancelled"}"# => MessageStatus::Cancelled,
            other => parse_json("message status", other)?,
        };
        Ok(Message {
            id: parse_id("message id", &self.id)?,
            conversation_id: parse_id("message conversation", &self.conversation_id)?,
            parent_id: parse_opt_id("message parent", self.parent_id)?,
            role,
            content: self.content,
            reasoning: self.reasoning,
            model_id: self.model_id,
            provider_id: self
                .provider_id
                .map(|p| enum_from_string::<ProviderKind>("message provider", &p))
                .transpose()?,
            attachments,
            tool_calls,
            usage: parse_opt_json("message usage", self.usage_json)?,
            latency: parse_opt_json("message latency", self.latency_json)?,
            created_at: from_micros("message created_at", self.created_at)?,
            status,
        })
    }
}

fn message_status_kind(status: &MessageStatus) -> &'static str {
    match status {
        MessageStatus::Pending => "pending",
        MessageStatus::Streaming => "streaming",
        MessageStatus::Complete => "complete",
        MessageStatus::Cancelled => "cancelled",
        MessageStatus::Error(_) => "error",
    }
}

type UsageColumns = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn usage_columns(usage: Option<&TokenUsage>) -> UsageColumns {
    match usage {
        Some(u) => (
            Some(i64::try_from(u.input_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.output_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.reasoning_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.cached_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.cache_creation_tokens).unwrap_or(i64::MAX)),
        ),
        None => (None, None, None, None, None),
    }
}

pub(crate) fn insert_message_tx(conn: &Connection, m: &Message) -> StoreResult<()> {
    let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) =
        usage_columns(m.usage.as_ref());
    conn.prepare_cached(
        "INSERT INTO messages (id, conversation_id, parent_id, role, content, reasoning, model_id,
             provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json,
             created_at, status, usage_input_tokens, usage_output_tokens, usage_reasoning_tokens,
             usage_cached_tokens, usage_cache_creation_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
    )?
    .execute(params![
        m.id.to_string(),
        m.conversation_id.to_string(),
        m.parent_id.map(|p| p.to_string()),
        enum_to_string(&m.role)?,
        m.content,
        m.reasoning,
        m.model_id,
        m.provider_id.as_ref().map(enum_to_string).transpose()?,
        serde_json::to_string(&m.attachments)?,
        serde_json::to_string(&m.tool_calls)?,
        opt_to_json(&m.usage)?,
        opt_to_json(&m.latency)?,
        serde_json::to_string(&m.status)?,
        to_micros(m.created_at),
        message_status_kind(&m.status),
        in_tok,
        out_tok,
        reason_tok,
        cache_tok,
        cache_create_tok,
    ])?;
    Ok(())
}

/// Messages.
impl Store {
    /// Inserts one message and bumps the conversation's `updated_at`.
    pub fn insert_message(&self, message: &Message) -> StoreResult<()> {
        self.with_tx(|tx| {
            if let Some(parent_id) = message.parent_id {
                validate_parent_in_conversation(
                    tx,
                    message.conversation_id,
                    message.id,
                    parent_id,
                )?;
            }
            insert_message_tx(tx, message)?;
            bump_updated_at(tx, message.conversation_id, message.created_at)
        })
    }

    /// Inserts many messages atomically (parents may appear after children).
    pub fn insert_messages(&self, messages: &[Message]) -> StoreResult<()> {
        self.with_tx(|tx| {
            let mut latest: HashMap<ConversationId, DateTime<Utc>> = HashMap::new();
            for m in messages {
                insert_message_tx(tx, m)?;
                latest
                    .entry(m.conversation_id)
                    .and_modify(|t| *t = (*t).max(m.created_at))
                    .or_insert(m.created_at);
            }
            for m in messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, m.conversation_id, m.id, parent_id)?;
                }
            }
            for (id, at) in latest {
                bump_updated_at(tx, id, at)?;
            }
            Ok(())
        })
    }

    /// Loads a single message.
    pub fn get_message(&self, id: MessageId) -> StoreResult<Message> {
        self.with_read_conn(|conn| {
            let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1");
            conn.query_row(&sql, params![id.to_string()], MessageRow::read)
                .optional()?
                .ok_or_else(|| StoreError::not_found("message", id))?
                .into_message()
        })
    }

    /// Overwrites every mutable field (content, reasoning, model, provider,
    /// attachments, tool calls, usage, latency, status) of an existing message.
    /// Identity, parent, role, conversation, and `created_at` never change.
    pub fn update_message(&self, m: &Message) -> StoreResult<()> {
        self.with_conn(|conn| {
            let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) =
                usage_columns(m.usage.as_ref());
            let n = conn
                .prepare_cached(
                    "UPDATE messages SET content = ?2, reasoning = ?3, model_id = ?4, provider_id = ?5,
                         attachments_json = ?6, tool_calls_json = ?7, usage_json = ?8,
                         latency_json = ?9, status_json = ?10, status = ?11,
                         usage_input_tokens = ?12, usage_output_tokens = ?13,
                         usage_reasoning_tokens = ?14, usage_cached_tokens = ?15,
                         usage_cache_creation_tokens = ?16
                     WHERE id = ?1",
                )?
                .execute(params![
                    m.id.to_string(),
                    m.content,
                    m.reasoning,
                    m.model_id,
                    m.provider_id.as_ref().map(enum_to_string).transpose()?,
                    serde_json::to_string(&m.attachments)?,
                    serde_json::to_string(&m.tool_calls)?,
                    opt_to_json(&m.usage)?,
                    opt_to_json(&m.latency)?,
                    serde_json::to_string(&m.status)?,
                    message_status_kind(&m.status),
                    in_tok,
                    out_tok,
                    reason_tok,
                    cache_tok,
                    cache_create_tok,
                ])?;
            expect_one(n, "message", m.id)
        })
    }

    /// Replaces a message's text (and reasoning), re-syncing the FTS index when
    /// the message is in a finalized status.
    pub fn update_message_content(
        &self,
        id: MessageId,
        content: &str,
        reasoning: Option<&str>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn
                .prepare_cached("UPDATE messages SET content = ?2, reasoning = ?3 WHERE id = ?1")?
                .execute(params![id.to_string(), content, reasoning])?;
            expect_one(n, "message", id)
        })
    }

    /// Appends streamed text and/or reasoning deltas to an existing message
    /// without transmitting the full accumulated content over the SQLite
    /// boundary.
    ///
    /// While the message's status is `pending` or `streaming`, the FTS5 update
    /// trigger is bypassed so periodic checkpoints do not churn the search
    /// index; the full text is indexed once when the message transitions to a
    /// finalized status (`complete`, `cancelled`, or `error`).
    pub fn append_message_content(
        &self,
        id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) -> StoreResult<()> {
        let reasoning_delta = reasoning_delta.filter(|s| !s.is_empty());
        if content_delta.is_empty() && reasoning_delta.is_none() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let n = match (content_delta.is_empty(), reasoning_delta) {
                (false, Some(r_delta)) => conn
                    .prepare_cached(
                        "UPDATE messages
                         SET content = content || ?2,
                             reasoning = COALESCE(reasoning, '') || ?3
                         WHERE id = ?1",
                    )?
                    .execute(params![id.to_string(), content_delta, r_delta])?,
                (false, None) => conn
                    .prepare_cached(
                        "UPDATE messages
                         SET content = content || ?2
                         WHERE id = ?1",
                    )?
                    .execute(params![id.to_string(), content_delta])?,
                (true, Some(r_delta)) => conn
                    .prepare_cached(
                        "UPDATE messages
                         SET reasoning = COALESCE(reasoning, '') || ?2
                         WHERE id = ?1",
                    )?
                    .execute(params![id.to_string(), r_delta])?,
                (true, None) => return Ok(()),
            };
            expect_one(n, "message", id)
        })
    }

    /// Updates a message's lifecycle status.
    pub fn update_message_status(&self, id: MessageId, status: &MessageStatus) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE messages SET status_json = ?2, status = ?3 WHERE id = ?1",
                params![
                    id.to_string(),
                    serde_json::to_string(status)?,
                    message_status_kind(status),
                ],
            )?;
            expect_one(n, "message", id)
        })
    }

    /// Records (or clears) token usage for a message.
    pub fn update_message_usage(
        &self,
        id: MessageId,
        usage: Option<&TokenUsage>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) = usage_columns(usage);
            let n = conn.execute(
                "UPDATE messages
                 SET usage_json = ?2,
                     usage_input_tokens = ?3,
                     usage_output_tokens = ?4,
                     usage_reasoning_tokens = ?5,
                     usage_cached_tokens = ?6,
                     usage_cache_creation_tokens = ?7
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    usage.map(serde_json::to_string).transpose()?,
                    in_tok,
                    out_tok,
                    reason_tok,
                    cache_tok,
                    cache_create_tok,
                ],
            )?;
            expect_one(n, "message", id)
        })
    }

    /// Records (or clears) latency metrics for a message.
    pub fn update_message_latency(
        &self,
        id: MessageId,
        latency: Option<&ResponseLatency>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE messages SET latency_json = ?2 WHERE id = ?1",
                params![
                    id.to_string(),
                    latency.map(serde_json::to_string).transpose()?
                ],
            )?;
            expect_one(n, "message", id)
        })
    }

    /// Replaces a message's tool call records.
    pub fn update_message_tool_calls(
        &self,
        id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE messages SET tool_calls_json = ?2 WHERE id = ?1",
                params![id.to_string(), serde_json::to_string(tool_calls)?],
            )?;
            expect_one(n, "message", id)
        })
    }

    /// Deletes a message and every descendant in one transaction, and points the
    /// conversation's `active_leaf` at `next_active_leaf`.
    ///
    /// The caller passes the leaf chosen by [`shale_core::ConversationTree::remove_subtree`],
    /// because the remembered branch preferences that decide it exist only in memory. It must
    /// be a surviving message of the same conversation, otherwise nothing is deleted.
    ///
    /// When the title was made from a deleted message, `replacement_title` replaces it in the
    /// same transaction. It pairs the new title with the message it was made from, if any.
    ///
    /// Existing triggers drop the FTS5 rows and refresh `message_count` / `last_preview`.
    /// Returns the number of deleted messages and their token usage, so callers can update
    /// cached cost summaries incrementally.
    pub fn delete_message_subtree(
        &self,
        id: MessageId,
        next_active_leaf: Option<MessageId>,
        replacement_title: Option<(&str, Option<MessageId>)>,
    ) -> StoreResult<(usize, Vec<DeletedUsageEntry>)> {
        self.with_tx(|tx| {
            let root = id.to_string();
            let conversation: String = tx
                .prepare_cached("SELECT conversation_id FROM messages WHERE id = ?1")?
                .query_row(params![root], |r| r.get(0))
                .optional()?
                .ok_or_else(|| StoreError::not_found("message", id))?;
            let conversation_id: ConversationId = parse_id("message conversation", &conversation)?;

            // `CROSS JOIN` pins the join order: walk the subtree, then look rows up by id.
            let removed_usage = collect_usage_entries(
                tx,
                &format!(
                    "{SUBTREE_CTE}
                     SELECT m.created_at, m.provider_id, m.model_id,
                            m.usage_input_tokens, m.usage_output_tokens,
                            m.usage_reasoning_tokens, m.usage_cached_tokens,
                            m.usage_cache_creation_tokens
                     FROM subtree CROSS JOIN messages m ON m.id = subtree.id
                     WHERE m.usage_input_tokens IS NOT NULL
                       AND m.provider_id IS NOT NULL
                       AND m.model_id IS NOT NULL"
                ),
                &root,
            )?;

            // `parent_id` is DEFERRABLE INITIALLY DEFERRED, so rows may go in any order.
            let deleted = tx
                .prepare_cached(&format!(
                    "{SUBTREE_CTE}
                     DELETE FROM messages WHERE id IN (SELECT id FROM subtree)"
                ))?
                .execute(params![root])?;

            if let Some(leaf) = next_active_leaf {
                validate_message_in_conversation(tx, conversation_id, leaf)?;
            }
            tx.prepare_cached("UPDATE conversations SET active_leaf = ?2 WHERE id = ?1")?
                .execute(params![
                    conversation,
                    next_active_leaf.map(|leaf| leaf.to_string())
                ])?;
            if let Some((title, source)) = replacement_title {
                tx.prepare_cached(
                    "UPDATE conversations SET title = ?2, title_source = ?3 WHERE id = ?1",
                )?
                .execute(params![
                    conversation,
                    title,
                    source.map(|message| message.to_string())
                ])?;
            }
            Ok((deleted, removed_usage))
        })
    }

    /// Returns the highest message `seq` currently stored, or `0` if no messages exist.
    pub fn max_message_seq(&self) -> StoreResult<i64> {
        self.with_conn(|conn| {
            let max_seq: i64 =
                conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM messages", [], |r| {
                    r.get(0)
                })?;
            Ok(max_seq)
        })
    }

    /// Marks every `pending`/`streaming` message as `cancelled`.
    ///
    /// Call once at startup: such rows can only exist if the previous process
    /// died mid-stream. Uses the partial index `idx_messages_in_progress` on
    /// the real `status` column. Returns the number of repaired messages.
    pub fn recover_interrupted_messages(&self) -> StoreResult<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE messages SET status_json = ?1, status = 'cancelled'
                 WHERE status IN ('pending', 'streaming')",
                params![serde_json::to_string(&MessageStatus::Cancelled)?],
            )?)
        })
    }

    /// Marks every `pending`/`streaming` message with `seq <= max_seq` as `cancelled`.
    ///
    /// Use with a `max_seq` captured via [`Self::max_message_seq`] before the engine begins
    /// processing commands so asynchronous startup recovery repairs orphaned rows from a prior
    /// crash without racing newly inserted live turns.
    pub fn recover_interrupted_messages_up_to(&self, max_seq: i64) -> StoreResult<usize> {
        if max_seq <= 0 {
            return Ok(0);
        }
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE messages SET status_json = ?1, status = 'cancelled'
                 WHERE seq <= ?2
                   AND status IN ('pending', 'streaming')",
                params![serde_json::to_string(&MessageStatus::Cancelled)?, max_seq],
            )?)
        })
    }

    /// Total number of stored messages across every conversation.
    pub fn count_messages(&self) -> StoreResult<u64> {
        self.with_read_conn(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            Ok(u64::try_from(n).unwrap_or(0))
        })
    }
}
