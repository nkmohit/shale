//! Conversation CRUD, tree persistence, and sidebar summaries.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{
    Conversation, ConversationId, ConversationSummary, ConversationTree, FolderId, Message,
    MessageId, PresetId, ProviderKind, TokenUsage,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::messages::{MESSAGE_COLUMNS, MessageRow, insert_message_tx};
use super::{
    enum_from_string, expect_one, from_micros, parse_id, parse_opt_id, to_micros,
    validate_message_in_conversation, validate_parent_in_conversation,
};

const CONVERSATION_COLUMNS: &str =
    "id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf";

struct ConversationRow {
    id: String,
    title: String,
    folder_id: Option<String>,
    pinned: bool,
    preset_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    active_leaf: Option<String>,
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
        })
    }

    fn into_conversation(self) -> StoreResult<Conversation> {
        Ok(Conversation {
            id: parse_id("conversation id", &self.id)?,
            title: self.title,
            folder_id: parse_opt_id("conversation folder", self.folder_id)?,
            pinned: self.pinned,
            preset_id: parse_opt_id("conversation preset", self.preset_id)?,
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
    conn.prepare_cached(
        "INSERT INTO conversations (id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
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
    ])?;
    Ok(())
}

/// Marker in `conversations.title_source` for a title typed by the user.
const USER_TITLE_SOURCE: &str = "user";

/// Where a conversation title came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleOrigin {
    /// Not recorded: the title was set on creation or import, or by an older version.
    Unknown,
    /// Typed by the user, so it must never be replaced automatically.
    User,
    /// Made automatically from this message and possibly the messages above it.
    Message(MessageId),
}

/// Token usage record returned by [`Store::delete_conversation_returning_usage`] and
/// [`Store::delete_message_subtree`].
pub type DeletedUsageEntry = (DateTime<Utc>, ProviderKind, String, TokenUsage);

/// Runs `sql` (one text parameter, columns in `created_at`, `provider_id`, `model_id`,
/// input, output, reasoning, cached, cache-creation order) and decodes the usage entries
/// about to be deleted. Rows from providers this build does not know are skipped, matching
/// the cost summary queries.
pub(super) fn collect_usage_entries(
    conn: &Connection,
    sql: &str,
    id: &str,
) -> StoreResult<Vec<DeletedUsageEntry>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params![id])?;
    let mut removed = Vec::new();
    while let Some(row) = rows.next()? {
        let created_micros: i64 = row.get(0)?;
        let provider: String = row.get(1)?;
        let model: String = row.get(2)?;
        let Ok(kind) = enum_from_string::<ProviderKind>("message provider", &provider) else {
            continue;
        };
        let created_at = from_micros("message created_at", created_micros)?;
        let usage = TokenUsage {
            input_tokens: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
            output_tokens: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
            reasoning_tokens: u64::try_from(row.get::<_, Option<i64>>(5)?.unwrap_or(0))
                .unwrap_or(0),
            cached_tokens: u64::try_from(row.get::<_, Option<i64>>(6)?.unwrap_or(0)).unwrap_or(0),
            cache_creation_tokens: u64::try_from(row.get::<_, Option<i64>>(7)?.unwrap_or(0))
                .unwrap_or(0),
        };
        removed.push((created_at, kind, model, usage));
    }
    Ok(removed)
}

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

    /// Renames a conversation to a title typed by the user ([`TitleOrigin::User`]).
    pub fn rename_conversation(&self, id: ConversationId, title: &str) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2, title_source = ?3 WHERE id = ?1",
                params![id.to_string(), title, USER_TITLE_SOURCE],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Sets a title generated from `source`, the deepest message whose text went into it.
    ///
    /// Returns `false` and changes nothing if `source` is no longer in the conversation, so
    /// a title that was being generated during a deletion cannot bring deleted text back.
    pub fn set_automatic_title(
        &self,
        id: ConversationId,
        title: &str,
        source: MessageId,
    ) -> StoreResult<bool> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2, title_source = ?3
                 WHERE id = ?1
                   AND EXISTS (SELECT 1 FROM messages WHERE id = ?3 AND conversation_id = ?1)",
                params![id.to_string(), title, source.to_string()],
            )?;
            Ok(n > 0)
        })
    }

    /// Returns where the current title of a conversation came from.
    pub fn conversation_title_origin(&self, id: ConversationId) -> StoreResult<TitleOrigin> {
        self.with_read_conn(|conn| {
            let source: Option<String> = conn
                .query_row(
                    "SELECT title_source FROM conversations WHERE id = ?1",
                    params![id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("conversation", id))?;
            Ok(match source.as_deref() {
                None => TitleOrigin::Unknown,
                Some(USER_TITLE_SOURCE) => TitleOrigin::User,
                Some(message) => {
                    TitleOrigin::Message(parse_id("conversation title source", message)?)
                }
            })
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
            let removed = collect_usage_entries(
                tx,
                "SELECT created_at, provider_id, model_id,
                        usage_input_tokens, usage_output_tokens,
                        usage_reasoning_tokens, usage_cached_tokens,
                        usage_cache_creation_tokens
                 FROM messages
                 WHERE conversation_id = ?1
                   AND usage_input_tokens IS NOT NULL
                   AND provider_id IS NOT NULL
                   AND model_id IS NOT NULL",
                &id.to_string(),
            )?;

            let deleted = tx.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )? > 0;
            Ok((deleted, removed))
        })
    }
}
