//! Message CRUD, streaming checkpoints, usage updates, and crash recovery.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use shale_core::{
    ConversationId, CoreError, KnowledgeCitation, Message, MessageId, MessageStatus, ProviderKind,
    ResponseLatency, Role, TextOrigin, TokenUsage, ToolApprovalState, ToolCallOutput,
    ToolCallRecord, UsageRecord,
};

use crate::attachments::{
    hydrate_attachments_conn, link_message_attachments_tx, prepare_attachments_tx,
    store_and_link_attachments_tx,
};
use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::conversations::{
    keep_branch_choices_before_insert_tx, move_active_leaf_tx, record_branch_choice_tx,
};
use super::usage_ledger::{
    image_count, insert_entry, mark_message_usage_counted_tx, sync_message_usage_tx,
};
use super::{
    bump_updated_at, enum_from_string, enum_to_string, expect_one, from_micros, opt_to_json,
    parse_id, parse_json, parse_opt_id, parse_opt_json, to_micros, validate_parent_in_conversation,
};

pub(super) const MESSAGE_COLUMNS: &str = "id, conversation_id, parent_id, role, content, reasoning, model_id, \
     provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json, created_at, reasoning_origin, citations_json, outside_origins_json, pricing_json, error_kind_json, fallback_from_model";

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
    reasoning_origin: Option<String>,
    citations_json: String,
    outside_origins_json: Option<String>,
    pricing_json: Option<String>,
    error_kind_json: Option<String>,
    fallback_from_model: Option<String>,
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
            reasoning_origin: r.get(14)?,
            citations_json: r.get(15)?,
            outside_origins_json: r.get(16)?,
            pricing_json: r.get(17)?,
            error_kind_json: r.get(18)?,
            fallback_from_model: r.get(19)?,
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
        let citations = if self.citations_json == "[]" {
            Vec::new()
        } else {
            // Sources are extra information, so damaged ones must not keep the
            // conversation from opening. The error text could quote the sources.
            serde_json::from_str(&self.citations_json).unwrap_or_else(|err| {
                tracing::warn!(
                    message_id = %self.id,
                    category = ?err.classify(),
                    "left out the unreadable sources of a message"
                );
                Vec::new()
            })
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
            reasoning_origin: self.reasoning_origin,
            model_id: self.model_id,
            provider_id: self
                .provider_id
                .map(|p| enum_from_string::<ProviderKind>("message provider", &p))
                .transpose()?,
            attachments,
            tool_calls,
            citations,
            usage: parse_opt_json("message usage", self.usage_json)?,
            latency: parse_opt_json("message latency", self.latency_json)?,
            pricing: parse_opt_json("message pricing", self.pricing_json)?,
            created_at: from_micros("message created_at", self.created_at)?,
            status,
            error_kind: parse_opt_json("message error kind", self.error_kind_json)?,
            fallback_from_model: self.fallback_from_model,
            outside_origins: parse_opt_json("message outside origins", self.outside_origins_json)?,
        })
    }
}

/// Calls `visit` for every message of a conversation, oldest first, with one in memory at
/// a time.
pub(crate) fn visit_messages(
    conn: &Connection,
    id: ConversationId,
    mut visit: impl FnMut(Message) -> StoreResult<()>,
) -> StoreResult<()> {
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id = ?1
         ORDER BY created_at, seq"
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let mut rows = statement.query(params![id.to_string()])?;
    while let Some(row) = rows.next()? {
        let mut message = MessageRow::read(row)?.into_message()?;
        hydrate_attachments_conn(conn, &mut message.attachments)?;
        visit(message)?;
    }
    Ok(())
}

fn message_status_kind(status: &MessageStatus) -> &'static str {
    match status {
        MessageStatus::Pending => "pending",
        MessageStatus::Streaming => "streaming",
        MessageStatus::Complete => "complete",
        MessageStatus::Cancelled => "cancelled",
        MessageStatus::EndedEarly(_) => "ended_early",
        MessageStatus::Error(_) => "error",
    }
}

pub(super) type UsageColumns = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

pub(super) fn usage_columns(usage: Option<&TokenUsage>) -> UsageColumns {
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

/// Inserts a message and records its usage, if any, in the usage ledger.
///
/// When the conversation is already stored, call [`keep_branch_choices_before_insert_tx`]
/// first.
pub(crate) fn insert_message_tx(conn: &Connection, m: &Message) -> StoreResult<()> {
    insert_message_row(conn, m)?;
    if m.usage.is_some() {
        sync_message_usage_tx(conn, m.id, m.usage.as_ref())?;
    }
    Ok(())
}

/// Inserts a message whose usage is shown but never added to the usage ledger,
/// now or by a later save: promoted Quick Ask answers, imported messages, and
/// compacted-branch copies.
pub(crate) fn insert_message_without_spend_tx(conn: &Connection, m: &Message) -> StoreResult<()> {
    insert_message_row(conn, m)?;
    if m.usage.is_some() {
        mark_message_usage_counted_tx(conn, m.id)?;
    }
    Ok(())
}

fn insert_message_row(conn: &Connection, m: &Message) -> StoreResult<()> {
    let message_id = m.id.to_string();
    let (attachments_json, desired_blobs) = prepare_attachments_tx(conn, &m.attachments)?;
    let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) =
        usage_columns(m.usage.as_ref());
    conn.prepare_cached(
        "INSERT INTO messages (id, conversation_id, parent_id, role, content, reasoning, model_id,
             provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json,
             created_at, status, usage_input_tokens, usage_output_tokens, usage_reasoning_tokens,
             usage_cached_tokens, usage_cache_creation_tokens, reasoning_origin,
             citations_json, outside_origins_json, generated_images, pricing_json, error_kind_json,
             fallback_from_model)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
    )?
    .execute(params![
        message_id,
        m.conversation_id.to_string(),
        m.parent_id.map(|p| p.to_string()),
        enum_to_string(&m.role)?,
        m.content,
        m.reasoning,
        m.model_id,
        m.provider_id.as_ref().map(enum_to_string).transpose()?,
        attachments_json,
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
        m.reasoning_origin,
        serde_json::to_string(&m.citations)?,
        opt_to_json(&m.outside_origins)?,
        image_count(m.generated_image_count()),
        opt_to_json(&m.pricing)?,
        opt_to_json(&m.error_kind)?,
        m.fallback_from_model,
    ])?;
    link_message_attachments_tx(conn, &message_id, &desired_blobs, false)?;
    Ok(())
}

/// Overwrites the mutable fields of a message row without touching the usage ledger.
pub(crate) fn update_message_tx(conn: &Connection, m: &Message) -> StoreResult<()> {
    let message_id = m.id.to_string();
    let (attachments_json, desired_blobs) = prepare_attachments_tx(conn, &m.attachments)?;
    let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) =
        usage_columns(m.usage.as_ref());
    let n = conn
        .prepare_cached(
            "UPDATE messages SET content = ?2, reasoning = ?3, model_id = ?4, provider_id = ?5,
                         attachments_json = ?6, tool_calls_json = ?7, usage_json = ?8,
                         latency_json = ?9, status_json = ?10, status = ?11,
                         usage_input_tokens = ?12, usage_output_tokens = ?13,
                         usage_reasoning_tokens = ?14, usage_cached_tokens = ?15,
                         usage_cache_creation_tokens = ?16, reasoning_origin = ?17,
                         citations_json = ?18,
                         outside_origins_json = COALESCE(?19, outside_origins_json),
                         generated_images = ?20, pricing_json = ?21, error_kind_json = ?22,
                         fallback_from_model = ?23
                     WHERE id = ?1",
        )?
        .execute(params![
            message_id,
            m.content,
            m.reasoning,
            m.model_id,
            m.provider_id.as_ref().map(enum_to_string).transpose()?,
            attachments_json,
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
            m.reasoning_origin,
            serde_json::to_string(&m.citations)?,
            opt_to_json(&m.outside_origins)?,
            image_count(m.generated_image_count()),
            opt_to_json(&m.pricing)?,
            if matches!(m.status, MessageStatus::Error(_)) {
                opt_to_json(&m.error_kind)?
            } else {
                None
            },
            m.fallback_from_model,
        ])?;
    expect_one(n, "message", m.id)?;
    link_message_attachments_tx(conn, &message_id, &desired_blobs, true)?;
    Ok(())
}

/// Like [`super::imported_conversation_exists_tx`], for a message.
pub(crate) fn imported_message_exists_tx(conn: &Connection, id: MessageId) -> StoreResult<bool> {
    let [own, imported] = id.known_forms();
    Ok(conn
        .prepare_cached("SELECT 1 FROM messages WHERE id IN (?1, ?2)")?
        .exists(params![own.to_string(), imported.to_string()])?)
}

/// Loads one message, or `None` if it does not exist.
pub(crate) fn message_by_id(conn: &Connection, id: &str) -> StoreResult<Option<Message>> {
    let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1");
    let Some(mut message) = conn
        .prepare_cached(&sql)?
        .query_row(params![id], MessageRow::read)
        .optional()?
        .map(MessageRow::into_message)
        .transpose()?
    else {
        return Ok(None);
    };
    hydrate_attachments_conn(conn, &mut message.attachments)?;
    Ok(Some(message))
}

/// Streams every message without holding more than one in memory.
pub(crate) fn for_each_message(
    conn: &Connection,
    mut visit: impl FnMut(Message) -> StoreResult<()>,
) -> StoreResult<()> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages ORDER BY seq"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let mut message = MessageRow::read(row)?.into_message()?;
        hydrate_attachments_conn(conn, &mut message.attachments)?;
        visit(message)?;
    }
    Ok(())
}

/// Like [`for_each_message`], for a single conversation.
pub(crate) fn for_each_message_in(
    conn: &Connection,
    conversation_id: &str,
    mut visit: impl FnMut(Message) -> StoreResult<()>,
) -> StoreResult<()> {
    let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id = ?1");
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![conversation_id])?;
    while let Some(row) = rows.next()? {
        let mut message = MessageRow::read(row)?.into_message()?;
        hydrate_attachments_conn(conn, &mut message.attachments)?;
        visit(message)?;
    }
    Ok(())
}

/// Messages.
impl Store {
    /// Inserts one message, marks the conversation as active now, and returns its new
    /// `updated_at`.
    ///
    /// That is the current time, or slightly more than the next conversation in the
    /// sidebar if the clock moved back. A caller that keeps the conversation in memory
    /// must take over the returned value, or the two would sort differently.
    pub fn insert_message(&self, message: &Message) -> StoreResult<DateTime<Utc>> {
        self.with_tx(|tx| {
            if let Some(parent_id) = message.parent_id {
                validate_parent_in_conversation(
                    tx,
                    message.conversation_id,
                    message.id,
                    parent_id,
                )?;
            }
            keep_branch_choices_before_insert_tx(tx, [message])?;
            insert_message_tx(tx, message)?;
            bump_updated_at(tx, message.conversation_id)
        })
    }

    /// Inserts many messages atomically (parents may appear after children) and marks
    /// each affected conversation as active now.
    pub fn insert_messages(&self, messages: &[Message]) -> StoreResult<()> {
        self.with_tx(|tx| {
            keep_branch_choices_before_insert_tx(tx, messages)?;
            let mut touched: HashSet<ConversationId> = HashSet::new();
            for m in messages {
                insert_message_tx(tx, m)?;
                touched.insert(m.conversation_id);
            }
            for m in messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, m.conversation_id, m.id, parent_id)?;
                }
            }
            for id in touched {
                bump_updated_at(tx, id)?;
            }
            Ok(())
        })
    }

    /// Inserts a compacted branch (root summary followed by copies of preserved
    /// messages, parents before children) atomically, without adding the copies'
    /// usage to the usage ledger. When `active_leaf` is set, points the
    /// conversation at it and records its branch choices. Returns the new `updated_at`.
    pub fn insert_compacted_branch(
        &self,
        conversation_id: ConversationId,
        messages: &[Message],
        active_leaf: Option<MessageId>,
    ) -> StoreResult<DateTime<Utc>> {
        self.with_tx(|tx| {
            let existing_updated_at: Option<i64> = tx
                .prepare_cached("SELECT updated_at FROM conversations WHERE id = ?1")?
                .query_row(params![conversation_id.to_string()], |r| r.get(0))
                .optional()?;
            let Some(existing_updated_at) = existing_updated_at else {
                return Err(StoreError::not_found("conversation", conversation_id));
            };
            if messages.is_empty() {
                if let Some(leaf) = active_leaf {
                    move_active_leaf_tx(tx, conversation_id, Some(leaf))?;
                }
                return from_micros("conversation updated_at", existing_updated_at);
            }
            keep_branch_choices_before_insert_tx(tx, messages)?;
            for m in messages {
                if m.conversation_id != conversation_id {
                    return Err(StoreError::Core(CoreError::ConversationMismatch {
                        message_id: m.id,
                        expected: conversation_id,
                        actual: m.conversation_id,
                    }));
                }
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, conversation_id, m.id, parent_id)?;
                }
                insert_message_without_spend_tx(tx, m)?;
            }
            let updated_at = bump_updated_at(tx, conversation_id)?;
            if let Some(leaf) = active_leaf {
                move_active_leaf_tx(tx, conversation_id, Some(leaf))?;
            }
            Ok(updated_at)
        })
    }

    /// Inserts a user message with the placeholder of its reply and makes the reply the active
    /// leaf, all or nothing. A failure therefore never leaves half a turn in the conversation,
    /// and the caller can hand the user's text back without duplicating it. Returns the new
    /// `updated_at`, as [`Self::insert_message`] does.
    pub fn insert_turn(&self, user: &Message, reply: &Message) -> StoreResult<DateTime<Utc>> {
        self.with_tx(|tx| {
            for message in [user, reply] {
                if let Some(parent_id) = message.parent_id {
                    validate_parent_in_conversation(
                        tx,
                        message.conversation_id,
                        message.id,
                        parent_id,
                    )?;
                }
                keep_branch_choices_before_insert_tx(tx, [message])?;
                insert_message_tx(tx, message)?;
            }
            let updated_at = bump_updated_at(tx, reply.conversation_id)?;
            move_active_leaf_tx(tx, reply.conversation_id, Some(reply.id))?;
            Ok(updated_at)
        })
    }

    /// Loads a single message.
    pub fn get_message(&self, id: MessageId) -> StoreResult<Message> {
        self.with_read_conn(|conn| {
            let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1");
            let mut message = conn
                .query_row(&sql, params![id.to_string()], MessageRow::read)
                .optional()?
                .ok_or_else(|| StoreError::not_found("message", id))?
                .into_message()?;
            hydrate_attachments_conn(conn, &mut message.attachments)?;
            Ok(message)
        })
    }

    /// Overwrites every mutable field (content, reasoning and its origin, model, provider,
    /// attachments, tool calls, citations, usage, latency, status) of an existing message.
    /// Outside origins that were saved before stay if `m` does not have any.
    /// Identity, parent, role, conversation, and `created_at` never change.
    pub fn update_message(&self, m: &Message) -> StoreResult<()> {
        self.with_tx(|conn| {
            update_message_tx(conn, m)?;
            if m.usage.is_some() {
                sync_message_usage_tx(conn, m.id, m.usage.as_ref())?;
            }
            Ok(())
        })
    }

    /// Like [`Store::update_message`], for a run that continued a reply whose earlier usage
    /// is already counted. `m.usage` is the sum of both parts, so only `added` goes into the
    /// usage ledger, as an entry of its own with its own date.
    pub fn update_continued_message(
        &self,
        m: &Message,
        added: Option<&UsageRecord>,
    ) -> StoreResult<()> {
        self.with_tx(|conn| {
            update_message_tx(conn, m)?;
            if let Some(added) = added {
                insert_entry(conn, added)?;
                // Later saves must not raise the first entry to the sum.
                mark_message_usage_counted_tx(conn, m.id)?;
            }
            Ok(())
        })
    }

    /// Settles a message whose task died, but only if it is still `pending` or
    /// `streaming`. Returns `false`, without changing anything, when the message
    /// already has a final status.
    ///
    /// The status check is part of the `UPDATE`, so a finished reply can never be
    /// overwritten. `m` may also be older than the row, because replies are saved
    /// while they stream: its text, reasoning, tool calls and attachments are
    /// each used only when they are longer than what is stored. Attachments of a reply are
    /// images that the model generated, which were paid for.
    pub fn settle_interrupted_message(&self, m: &Message) -> StoreResult<bool> {
        self.with_tx(|tx| {
            let id = m.id.to_string();
            let existing: Option<(String, i64)> = tx
                .query_row(
                    "SELECT status,
                            COALESCE(CASE WHEN json_valid(attachments_json)
                                          THEN json_array_length(attachments_json)
                                          ELSE 0 END, 0)
                     FROM messages WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((status, existing_att_len)) = existing else {
                return Err(StoreError::not_found("message", m.id));
            };
            if status != "pending" && status != "streaming" {
                return Ok(false);
            }
            let replacement_attachments =
                if !m.attachments.is_empty() && (m.attachments.len() as i64) > existing_att_len {
                    Some(store_and_link_attachments_tx(
                        tx,
                        &id,
                        &m.attachments,
                        true,
                    )?)
                } else {
                    None
                };
            // Lengths are compared as blobs because `length` of a text value stops
            // at the first NUL character.
            let updated = tx.execute(
                "UPDATE messages
                 SET content = CASE
                         WHEN length(CAST(?2 AS BLOB)) > length(CAST(content AS BLOB))
                         THEN ?2 ELSE content END,
                     reasoning = CASE
                         WHEN COALESCE(length(CAST(?3 AS BLOB)), 0)
                             > COALESCE(length(CAST(reasoning AS BLOB)), 0)
                         THEN ?3 ELSE reasoning END,
                     tool_calls_json = CASE
                         WHEN json_array_length(?4) > json_array_length(tool_calls_json)
                         THEN ?4 ELSE tool_calls_json END,
                     attachments_json = COALESCE(?7, attachments_json),
                     generated_images = MAX(generated_images, ?8),
                     provider_id = COALESCE(?9, provider_id),
                     model_id = COALESCE(?10, model_id),
                     fallback_from_model = COALESCE(?11, fallback_from_model),
                     pricing_json = CASE
                         WHEN ?11 IS NOT NULL THEN ?12
                         ELSE COALESCE(?12, pricing_json) END,
                     status_json = ?5,
                     status = ?6,
                     error_kind_json = ?13
                 WHERE id = ?1 AND status IN ('pending', 'streaming')",
                params![
                    id,
                    m.content,
                    m.reasoning,
                    serde_json::to_string(&m.tool_calls)?,
                    serde_json::to_string(&m.status)?,
                    message_status_kind(&m.status),
                    replacement_attachments,
                    m.generated_image_count() as i64,
                    m.provider_id.as_ref().map(enum_to_string).transpose()?,
                    m.model_id,
                    m.fallback_from_model,
                    opt_to_json(&m.pricing)?,
                    if matches!(m.status, MessageStatus::Error(_)) {
                        opt_to_json(&m.error_kind)?
                    } else {
                        None
                    },
                ],
            )?;
            Ok(updated > 0)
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
    /// finalized status (`complete`, `cancelled`, `ended_early`, or `error`).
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
                "UPDATE messages
                 SET status_json = ?2,
                     status = ?3,
                     error_kind_json = CASE WHEN ?3 = 'error' THEN error_kind_json ELSE NULL END
                 WHERE id = ?1",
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
        self.with_tx(|conn| {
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
            expect_one(n, "message", id)?;
            sync_message_usage_tx(conn, id, usage)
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

    /// Replaces the sources of a message.
    pub fn update_message_citations(
        &self,
        id: MessageId,
        citations: &[KnowledgeCitation],
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE messages SET citations_json = ?2 WHERE id = ?1",
                params![id.to_string(), serde_json::to_string(citations)?],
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
    /// `parent_choice` is the choice that the tree now remembers at the parent of `id`, if
    /// any. Without it, a reload would open the newest child there.
    ///
    /// When the title was made from a deleted message, `replacement_title` replaces it in the
    /// same transaction. It pairs the new title with the message it was made from, if any.
    ///
    /// Existing triggers drop the FTS5 rows and refresh `message_count` / `last_preview`.
    /// The usage ledger keeps the spend of the deleted messages. Returns their number.
    pub fn delete_message_subtree(
        &self,
        id: MessageId,
        next_active_leaf: Option<MessageId>,
        parent_choice: Option<(MessageId, MessageId)>,
        replacement_title: Option<(&str, Option<MessageId>)>,
    ) -> StoreResult<usize> {
        self.with_tx(|tx| {
            let root = id.to_string();
            let conversation: String = tx
                .prepare_cached("SELECT conversation_id FROM messages WHERE id = ?1")?
                .query_row(params![root], |r| r.get(0))
                .optional()?
                .ok_or_else(|| StoreError::not_found("message", id))?;
            let conversation_id: ConversationId = parse_id("message conversation", &conversation)?;

            // `parent_id` is DEFERRABLE INITIALLY DEFERRED, so rows may go in any order.
            let deleted = tx
                .prepare_cached(&format!(
                    "{SUBTREE_CTE}
                     DELETE FROM messages WHERE id IN (SELECT id FROM subtree)"
                ))?
                .execute(params![root])?;

            tx.prepare_cached(
                "DELETE FROM branch_choices WHERE conversation_id = ?1
                   AND child_id NOT IN (SELECT id FROM messages WHERE conversation_id = ?1)",
            )?
            .execute(params![conversation])?;
            if let Some((parent, child)) = parent_choice {
                record_branch_choice_tx(tx, conversation_id, parent, child)?;
            }
            move_active_leaf_tx(tx, conversation_id, next_active_leaf)?;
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
            Ok(deleted)
        })
    }

    /// Replaces [`Message::outside_origins`] of a message.
    pub fn update_message_outside_origins(
        &self,
        id: MessageId,
        origins: &[TextOrigin],
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE messages SET outside_origins_json = ?2 WHERE id = ?1",
                params![id.to_string(), serde_json::to_string(origins)?],
            )?;
            expect_one(n, "message", id)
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

    /// Marks every `pending`/`streaming` message as `cancelled` and rewrites any
    /// `Pending` or `Approved`-without-output tool calls on those rows to
    /// `Denied { reason: "interrupted" }` with an error output.
    ///
    /// Call once at startup: such rows can only exist if the previous process
    /// died mid-stream. Uses the partial index `idx_messages_in_progress` on
    /// the real `status` column. Returns the number of repaired messages.
    pub fn recover_interrupted_messages(&self) -> StoreResult<usize> {
        self.with_conn(|conn| recover_interrupted_messages_tx(conn, None))
    }

    /// Marks every `pending`/`streaming` message with `seq <= max_seq` as
    /// `cancelled` and rewrites any `Pending` or `Approved`-without-output tool
    /// calls on those rows to `Denied { reason: "interrupted" }` with an error
    /// output.
    ///
    /// Use with a `max_seq` captured via [`Self::max_message_seq`] before the engine begins
    /// processing commands so asynchronous startup recovery repairs orphaned rows from a prior
    /// crash without racing newly inserted live turns.
    pub fn recover_interrupted_messages_up_to(&self, max_seq: i64) -> StoreResult<usize> {
        self.with_conn(|conn| recover_interrupted_messages_tx(conn, Some(max_seq)))
    }

    /// Total number of stored messages across every conversation.
    pub fn count_messages(&self) -> StoreResult<u64> {
        self.with_read_conn(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            Ok(u64::try_from(n).unwrap_or(0))
        })
    }
}

const INTERRUPTED_TOOL_REASON: &str = "interrupted";

fn recover_interrupted_tool_calls(tool_calls: &mut [ToolCallRecord]) -> bool {
    let mut changed = false;
    for tc in tool_calls {
        let error_message = match tc.approval {
            ToolApprovalState::Pending => {
                "Tool call was interrupted before approval and was not executed."
            }
            ToolApprovalState::Approved if tc.output.is_none() => {
                "Tool call was interrupted before completion."
            }
            ToolApprovalState::Approved
            | ToolApprovalState::Denied { .. }
            | ToolApprovalState::Cancelled { .. } => continue,
        };
        tc.approval = ToolApprovalState::Denied {
            reason: INTERRUPTED_TOOL_REASON.to_owned(),
        };
        if tc.output.is_none() {
            tc.output = Some(ToolCallOutput {
                content: error_message.to_owned(),
                is_error: true,
                structured_content: None,
                parts: Vec::new(),
            });
        }
        changed = true;
    }
    changed
}

fn recover_interrupted_messages_tx(
    conn: &mut Connection,
    max_seq: Option<i64>,
) -> StoreResult<usize> {
    if max_seq.is_some_and(|cutoff| cutoff <= 0) {
        return Ok(0);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows: Vec<(String, String)> = match max_seq {
        Some(cutoff) => {
            let mut stmt = tx.prepare(
                "SELECT id, tool_calls_json FROM messages
                 WHERE seq <= ?1
                   AND status IN ('pending', 'streaming')
                   AND tool_calls_json != '[]'",
            )?;
            let mapped = stmt.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?;
            mapped.collect::<Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = tx.prepare(
                "SELECT id, tool_calls_json FROM messages
                 WHERE status IN ('pending', 'streaming')
                   AND tool_calls_json != '[]'",
            )?;
            let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            mapped.collect::<Result<Vec<_>, _>>()?
        }
    };
    for (id, tool_calls_json) in rows {
        let mut tool_calls: Vec<ToolCallRecord> = match serde_json::from_str(&tool_calls_json) {
            Ok(records) => records,
            Err(err) => {
                // Corrupt tool-call JSON must not keep startup recovery from clearing status.
                tracing::warn!(
                    message_id = %id,
                    category = ?err.classify(),
                    "skipped unreadable tool calls during crash recovery"
                );
                continue;
            }
        };
        if recover_interrupted_tool_calls(&mut tool_calls) {
            tx.execute(
                "UPDATE messages SET tool_calls_json = ?2 WHERE id = ?1",
                params![id, serde_json::to_string(&tool_calls)?],
            )?;
        }
    }
    let cancelled_json = serde_json::to_string(&MessageStatus::Cancelled)?;
    let repaired = match max_seq {
        Some(cutoff) => tx.execute(
            "UPDATE messages SET status_json = ?1, status = 'cancelled'
             WHERE seq <= ?2
               AND status IN ('pending', 'streaming')",
            params![cancelled_json, cutoff],
        )?,
        None => tx.execute(
            "UPDATE messages SET status_json = ?1, status = 'cancelled'
             WHERE status IN ('pending', 'streaming')",
            params![cancelled_json],
        )?,
    };
    tx.commit()?;
    Ok(repaired)
}
