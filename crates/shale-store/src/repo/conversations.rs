//! Conversation CRUD, tree persistence, and sidebar summaries.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{
    Conversation, ConversationId, ConversationSummary, ConversationTree, FolderId, Message,
    MessageId, ModelBinding, ModelParams, PresetId, ProviderKind, TokenUsage,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::messages::{MESSAGE_COLUMNS, MessageRow, insert_message_tx};
use super::{
    enum_from_string, enum_to_string, expect_one, from_micros, opt_to_json, parse_id, parse_opt_id,
    parse_opt_json, to_micros, validate_message_in_conversation, validate_parent_in_conversation,
};

const CONVERSATION_COLUMNS: &str =
    "id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf,
     provider_id, provider_kind, model_id, endpoint_class, scanned_url, model_chosen, params_json";

struct ConversationRow {
    id: String,
    title: String,
    folder_id: Option<String>,
    pinned: bool,
    preset_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    active_leaf: Option<String>,
    provider_id: Option<String>,
    provider_kind: Option<String>,
    model_id: Option<String>,
    endpoint_class: Option<String>,
    scanned_url: Option<String>,
    model_chosen: bool,
    params_json: Option<String>,
}

impl ConversationRow {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            title: r.get(1)?,
            folder_id: r.get(2)?,
            pinned: r.get(3)?,
            preset_id: r.get(4)?,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
            active_leaf: r.get(7)?,
            provider_id: r.get(8)?,
            provider_kind: r.get(9)?,
            model_id: r.get(10)?,
            endpoint_class: r.get(11)?,
            scanned_url: r.get(12)?,
            model_chosen: r.get(13)?,
            params_json: r.get(14)?,
        })
    }

    fn into_conversation(self) -> StoreResult<Conversation> {
        let model_binding = match (self.provider_kind, self.model_id) {
            (Some(kind), Some(model_id)) => Some(ModelBinding {
                provider_id: parse_opt_id("conversation provider", self.provider_id)?,
                provider: enum_from_string("conversation provider kind", &kind)?,
                model_id,
                endpoint: self
                    .endpoint_class
                    .map(|class| enum_from_string("conversation endpoint class", &class))
                    .transpose()?,
                scanned_url: self.scanned_url,
                chosen_by_user: self.model_chosen,
            }),
            _ => None,
        };
        Ok(Conversation {
            id: parse_id("conversation id", &self.id)?,
            title: self.title,
            folder_id: parse_opt_id("conversation folder", self.folder_id)?,
            pinned: self.pinned,
            preset_id: parse_opt_id("conversation preset", self.preset_id)?,
            model_binding,
            model_params: parse_opt_json("conversation params", self.params_json)?,
            created_at: from_micros("conversation created_at", self.created_at)?,
            updated_at: from_micros("conversation updated_at", self.updated_at)?,
            active_leaf: parse_opt_id("conversation active_leaf", self.active_leaf)?,
        })
    }
}

pub(crate) fn conversation_exists_tx(conn: &Connection, id: ConversationId) -> StoreResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM conversations WHERE id = ?1",
            params![id.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub(crate) fn insert_conversation_tx(conn: &Connection, c: &Conversation) -> StoreResult<()> {
    let model = c.model_binding.as_ref();
    conn.prepare_cached(
        "INSERT INTO conversations (id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf,
                                    provider_id, provider_kind, model_id, endpoint_class,
                                    scanned_url, model_chosen, params_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )?
    .execute(params![
        c.id.to_string(),
        c.title,
        c.folder_id.map(|f| f.to_string()),
        c.pinned,
        c.preset_id.map(|p| p.to_string()),
        to_micros(c.created_at),
        to_micros(c.updated_at),
        c.active_leaf.map(|m| m.to_string()),
        model.and_then(|m| m.provider_id).map(|p| p.to_string()),
        model.map(|m| enum_to_string(&m.provider)).transpose()?,
        model.map(|m| m.model_id.as_str()),
        model.and_then(|m| m.endpoint.as_ref()).map(enum_to_string).transpose()?,
        model.and_then(|m| m.scanned_url.as_deref()),
        model.is_some_and(|m| m.chosen_by_user),
        opt_to_json(&c.model_params)?,
    ])?;
    Ok(())
}

/// Token usage record returned by [`Store::delete_conversation_returning_usage`].
pub type DeletedUsageEntry = (DateTime<Utc>, ProviderKind, String, TokenUsage);

type RawConversationSummaryRow = (
    String,
    String,
    Option<String>,
    bool,
    Option<String>,
    i64,
    i64,
    i64,
    Option<String>,
);

fn read_conversation_summary_row(r: &Row<'_>) -> rusqlite::Result<RawConversationSummaryRow> {
    Ok((
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, Option<String>>(2)?,
        r.get::<_, bool>(3)?,
        r.get::<_, Option<String>>(4)?,
        r.get::<_, i64>(5)?,
        r.get::<_, i64>(6)?,
        r.get::<_, i64>(7)?,
        r.get::<_, Option<String>>(8)?,
    ))
}

fn build_conversation_summary(row: RawConversationSummaryRow) -> StoreResult<ConversationSummary> {
    let (id, title, folder_id, pinned, preset_id, created, updated, count, preview) = row;
    Ok(ConversationSummary {
        id: parse_id("conversation id", &id)?,
        title,
        folder_id: parse_opt_id("conversation folder", folder_id)?,
        pinned,
        preset_id: parse_opt_id("conversation preset", preset_id)?,
        created_at: from_micros("conversation created_at", created)?,
        updated_at: from_micros("conversation updated_at", updated)?,
        message_count: usize::try_from(count).unwrap_or(0),
        preview,
    })
}

fn load_conversation(conn: &Connection, id: ConversationId) -> StoreResult<Conversation> {
    let sql = format!("SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE id = ?1");
    conn.query_row(&sql, params![id.to_string()], ConversationRow::read)
        .optional()?
        .ok_or_else(|| StoreError::not_found("conversation", id))?
        .into_conversation()
}

/// Conversations.
impl Store {
    /// Inserts a new conversation header.
    pub fn create_conversation(&self, conversation: &Conversation) -> StoreResult<()> {
        self.with_conn(|conn| insert_conversation_tx(conn, conversation))
    }

    /// Returns `true` if the conversation exists.
    pub fn conversation_exists(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_read_conn(|conn| conversation_exists_tx(conn, id))
    }

    /// Loads a conversation header without its messages.
    pub fn get_conversation(&self, id: ConversationId) -> StoreResult<Conversation> {
        self.with_read_conn(|conn| load_conversation(conn, id))
    }

    /// Loads the whole conversation (every branch) in one indexed query.
    pub fn load_tree(&self, id: ConversationId) -> StoreResult<ConversationTree> {
        self.record_load_tree_call();
        let (conversation, raw_rows) = self.with_read_snapshot(|conn| {
            let conversation = load_conversation(conn, id)?;
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(params![id.to_string()], MessageRow::read)?;
            let mut raw_rows = Vec::new();
            for row in rows {
                raw_rows.push(row?);
            }
            Ok((conversation, raw_rows))
        })?;
        let mut messages = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            messages.push(row.into_message()?);
        }
        Ok(ConversationTree::from_messages(conversation, messages)?)
    }

    /// Persists a complete tree (header and every message) atomically.
    ///
    /// Useful for forks produced by [`ConversationTree::fork_from`].
    pub fn save_tree(&self, tree: &ConversationTree) -> StoreResult<()> {
        let mut messages: Vec<&Message> = tree.all_messages().collect();
        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        self.with_tx(|tx| {
            let conv = tree.conversation();
            insert_conversation_tx(tx, conv)?;
            for m in &messages {
                insert_message_tx(tx, m)?;
            }
            for m in &messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, m.conversation_id, m.id, parent_id)?;
                }
            }
            if let Some(leaf_id) = conv.active_leaf {
                validate_message_in_conversation(tx, conv.id, leaf_id)?;
            }
            Ok(())
        })
    }

    /// Lists conversations: pinned first, then most recently updated.
    pub fn list_conversations(&self) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_where(None)
    }

    /// Lists conversations in `folder` (`None` = unfiled), same ordering.
    pub fn list_conversations_in_folder(
        &self,
        folder: Option<FolderId>,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_where(Some(folder))
    }

    /// Loads a single conversation's sidebar summary by primary key without
    /// scanning the full conversations table.
    pub fn get_conversation_summary(&self, id: ConversationId) -> StoreResult<ConversationSummary> {
        self.with_conn(|conn| {
            let row = conn
                .prepare_cached(
                    "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id,
                            c.created_at, c.updated_at, c.message_count, c.last_preview
                     FROM conversations c
                     WHERE c.id = ?1",
                )?
                .query_row(params![id.to_string()], read_conversation_summary_row)
                .optional()?
                .ok_or_else(|| StoreError::not_found("conversation", id))?;
            build_conversation_summary(row)
        })
    }

    fn list_conversations_where(
        &self,
        folder: Option<Option<FolderId>>,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.with_read_conn(|conn| {
            let filter = match folder {
                None => "",
                Some(None) => "WHERE c.folder_id IS NULL",
                Some(Some(_)) => "WHERE c.folder_id = ?1",
            };
            let sql = format!(
                "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id,
                        c.created_at, c.updated_at, c.message_count, c.last_preview
                 FROM conversations c {filter}
                 ORDER BY c.pinned DESC, c.updated_at DESC, c.id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = match folder {
                Some(Some(f)) => stmt
                    .query_map(params![f.to_string()], read_conversation_summary_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                _ => stmt
                    .query_map([], read_conversation_summary_row)?
                    .collect::<Result<Vec<_>, _>>()?,
            };
            rows.into_iter().map(build_conversation_summary).collect()
        })
    }

    /// Renames a conversation.
    pub fn rename_conversation(&self, id: ConversationId, title: &str) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2 WHERE id = ?1",
                params![id.to_string(), title],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Pins or unpins a conversation.
    pub fn set_conversation_pinned(&self, id: ConversationId, pinned: bool) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET pinned = ?2 WHERE id = ?1",
                params![id.to_string(), pinned],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Moves a conversation into `folder` (`None` removes it from any folder).
    pub fn move_conversation_to_folder(
        &self,
        id: ConversationId,
        folder: Option<FolderId>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET folder_id = ?2 WHERE id = ?1",
                params![id.to_string(), folder.map(|f| f.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Sets the preset associated with a conversation.
    pub fn set_conversation_preset(
        &self,
        id: ConversationId,
        preset: Option<PresetId>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET preset_id = ?2 WHERE id = ?1",
                params![id.to_string(), preset.map(|p| p.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Binds a conversation to the preset, model, and parameters it continues with.
    pub fn set_conversation_selection(
        &self,
        id: ConversationId,
        preset: Option<PresetId>,
        model: &ModelBinding,
        params: &ModelParams,
    ) -> StoreResult<()> {
        let provider_kind = enum_to_string(&model.provider)?;
        let endpoint_class = model.endpoint.as_ref().map(enum_to_string).transpose()?;
        let params_json = serde_json::to_string(params)?;
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations
                 SET preset_id = ?2, provider_id = ?3, provider_kind = ?4,
                     model_id = ?5, endpoint_class = ?6, scanned_url = ?7,
                     model_chosen = ?8, params_json = ?9
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    preset.map(|p| p.to_string()),
                    model.provider_id.map(|p| p.to_string()),
                    provider_kind,
                    model.model_id,
                    endpoint_class,
                    model.scanned_url,
                    model.chosen_by_user,
                    params_json,
                ],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Updates which leaf message is the active branch tip.
    pub fn set_active_leaf(&self, id: ConversationId, leaf: Option<MessageId>) -> StoreResult<()> {
        self.with_tx(|tx| {
            if let Some(leaf_id) = leaf {
                if !conversation_exists_tx(tx, id)? {
                    return Err(StoreError::not_found("conversation", id));
                }
                validate_message_in_conversation(tx, id, leaf_id)?;
            }
            let n = tx.execute(
                "UPDATE conversations SET active_leaf = ?2 WHERE id = ?1",
                params![id.to_string(), leaf.map(|m| m.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Deletes a conversation; messages and their FTS rows cascade away.
    /// Returns `false` if it did not exist.
    pub fn delete_conversation(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }

    /// Deletes a conversation atomically and returns the token-usage entries
    /// that belonged to it so callers can update cached cost summaries
    /// incrementally without rescanning the full `messages` table.
    pub fn delete_conversation_returning_usage(
        &self,
        id: ConversationId,
    ) -> StoreResult<(bool, Vec<DeletedUsageEntry>)> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached(
                "SELECT created_at, provider_id, model_id,
                        usage_input_tokens, usage_output_tokens,
                        usage_reasoning_tokens, usage_cached_tokens,
                        usage_cache_creation_tokens
                 FROM messages
                 WHERE conversation_id = ?1
                   AND usage_input_tokens IS NOT NULL
                   AND provider_id IS NOT NULL
                   AND model_id IS NOT NULL",
            )?;
            let mut rows = stmt.query(params![id.to_string()])?;
            let mut removed = Vec::new();
            while let Some(row) = rows.next()? {
                let created_micros: i64 = row.get(0)?;
                let provider: String = row.get(1)?;
                let model: String = row.get(2)?;
                let Ok(kind) = enum_from_string::<ProviderKind>("message provider", &provider)
                else {
                    continue;
                };
                let created_at = from_micros("message created_at", created_micros)?;
                let usage = TokenUsage {
                    input_tokens: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    output_tokens: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                    reasoning_tokens: u64::try_from(row.get::<_, Option<i64>>(5)?.unwrap_or(0))
                        .unwrap_or(0),
                    cached_tokens: u64::try_from(row.get::<_, Option<i64>>(6)?.unwrap_or(0))
                        .unwrap_or(0),
                    cache_creation_tokens: u64::try_from(
                        row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    )
                    .unwrap_or(0),
                };
                removed.push((created_at, kind, model, usage));
            }
            drop(rows);
            drop(stmt);

            let deleted = tx.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )? > 0;
            Ok((deleted, removed))
        })
    }
}
