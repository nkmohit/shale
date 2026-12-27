//! Repository layer: CRUD for every persisted entity plus cost analytics.

mod analytics;
mod arena;
mod composer_drafts;
pub(crate) mod conversations;
mod folders;
mod mcp;
mod messages;
mod presets;
mod prompts;
mod providers;
mod ratings;
mod request_snapshots;
mod row_check;
mod settings;
mod usage_ledger;

use std::str::FromStr;

use chrono::{DateTime, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use shale_core::{ConversationId, CoreError, MessageId};

use crate::error::{StoreError, StoreResult};

pub use conversations::TitleOrigin;
pub use mcp::{
    LenientMcpServers, McpCredentialMigration, McpServerImport, mcp_arg_account, mcp_env_account,
    mcp_header_account, mcp_url_path_account, mcp_url_query_account,
};

pub(crate) use arena::{insert_arena_session_tx, visit_arena_sessions};
pub(crate) use composer_drafts::delete_composer_draft_tx;
pub(crate) use conversations::{
    advance_conversation_tx, conversation_exists_tx, extend_active_branch_tx,
    imported_conversation_exists_tx, insert_branch_choices_tx, insert_conversation_tx,
    is_local_chat_tx, keep_branch_choices_before_insert_tx, keeps_chat_local,
    load_conversation_without_params, move_active_leaf_tx, set_conversation_tags_tx,
    set_local_only_tx,
};
pub(crate) use folders::{topo_sort_folder_ids, topo_sort_folders, validate_folder_parent_tx};
pub(crate) use messages::{
    for_each_message, for_each_message_in, imported_message_exists_tx, insert_message_tx,
    insert_message_without_spend_tx, message_by_id, update_message_tx, visit_messages,
};
pub use presets::DELETED_SERVER_LIMITS_KEY;
pub(crate) use presets::{
    deleted_server_limits_tx, remember_server_limit_tx, set_deleted_server_limits_tx,
    upsert_preset_tx,
};
pub(crate) use prompts::{
    decode_prompt_template_row, prompt_template_by_id, upsert_prompt_template_tx,
};
pub(crate) use providers::upsert_provider_config_tx;
pub(crate) use ratings::insert_message_rating_tx;
pub(crate) use row_check::{KEYED_ROW_CHECKS, ROW_CHECKS, RowCheck};
pub(crate) use settings::{delete_setting_tx, get_setting_tx, set_setting_tx};
pub(crate) use usage_ledger::{mark_message_usage_counted_tx, mark_received_usage_counted_tx};

// ---------------------------------------------------------------------------
// Encoding helpers
// ---------------------------------------------------------------------------

pub(crate) fn to_micros(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_micros()
}

pub(crate) fn from_micros(ctx: &'static str, micros: i64) -> StoreResult<DateTime<Utc>> {
    DateTime::from_timestamp_micros(micros)
        .ok_or_else(|| StoreError::corrupt(ctx, format!("timestamp out of range: {micros}")))
}

/// Serializes a unit-variant enum to its bare string form (e.g. `"assistant"`).
pub(crate) fn enum_to_string<T: Serialize>(value: &T) -> StoreResult<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        other => Err(StoreError::corrupt(
            "enum encoding",
            format!("expected string variant, got {other}"),
        )),
    }
}

pub(crate) fn enum_from_string<T: DeserializeOwned>(
    ctx: &'static str,
    value: &str,
) -> StoreResult<T> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(|e| StoreError::corrupt(ctx, e))
}

pub(crate) fn parse_id<T: FromStr<Err = uuid::Error>>(
    ctx: &'static str,
    s: &str,
) -> StoreResult<T> {
    s.parse::<T>()
        .map_err(|e| StoreError::corrupt(ctx, format!("invalid id {s:?}: {e}")))
}

pub(super) fn parse_opt_id<T: FromStr<Err = uuid::Error>>(
    ctx: &'static str,
    s: Option<String>,
) -> StoreResult<Option<T>> {
    s.map(|s| parse_id::<T>(ctx, &s)).transpose()
}

pub(crate) fn parse_json<T: DeserializeOwned>(ctx: &'static str, s: &str) -> StoreResult<T> {
    serde_json::from_str(s).map_err(|e| StoreError::corrupt(ctx, e))
}

pub(super) fn parse_opt_json<T: DeserializeOwned>(
    ctx: &'static str,
    s: Option<String>,
) -> StoreResult<Option<T>> {
    s.map(|s| parse_json(ctx, &s)).transpose()
}

pub(super) fn opt_to_json<T: Serialize>(v: &Option<T>) -> StoreResult<Option<String>> {
    v.as_ref()
        .map(|v| serde_json::to_string(v).map_err(StoreError::from))
        .transpose()
}

/// Whether `error` is about the content of one row, while the database itself works. An
/// export can then leave out this row and go on.
pub(crate) fn is_damaged_row(error: &StoreError) -> bool {
    use rusqlite::Error;
    matches!(
        error,
        StoreError::Json(_)
            | StoreError::Corrupt { .. }
            | StoreError::Core(_)
            | StoreError::Sqlite(
                Error::InvalidColumnType(..)
                    | Error::FromSqlConversionFailure(..)
                    | Error::IntegralValueOutOfRange(..)
                    | Error::Utf8Error(..),
            )
    )
}

/// The start of a text column to name a row by, also if the row is damaged.
pub(crate) fn readable_start(row: &Row<'_>, column: usize) -> String {
    const MAX_BYTES: usize = 1000;
    let bytes = match row.get_ref(column) {
        Ok(ValueRef::Text(bytes) | ValueRef::Blob(bytes)) => bytes,
        _ => return String::new(),
    };
    String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]).into_owned()
}

// ---------------------------------------------------------------------------
// Shared transaction helpers
// ---------------------------------------------------------------------------

pub(crate) fn next_sort(conn: &Connection, table: &'static str) -> StoreResult<i64> {
    let sql = format!("SELECT COALESCE(MAX(sort_order), -1) + 1 FROM {table}");
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

/// Moves `updated_at` forward to `at`, the time of something done on another device.
pub(crate) fn raise_updated_at(
    conn: &Connection,
    id: ConversationId,
    at: DateTime<Utc>,
) -> StoreResult<()> {
    conn.prepare_cached("UPDATE conversations SET updated_at = MAX(updated_at, ?2) WHERE id = ?1")?
        .execute(params![id.to_string(), to_micros(at)])?;
    Ok(())
}

/// Marks a conversation as active now and returns the `updated_at` it stored.
///
/// Deliberately not `MAX(updated_at, now)`: if the clock was ahead and has been
/// corrected, the old value is in the future and would pin the conversation above
/// newer activity until the clock caught up.
///
/// Writing to a conversation must not move it down in the sidebar either. If its old
/// value is later than now, it therefore stays just above the next conversation that
/// sorted below it (pinned and unpinned ones are listed apart), and gets the current
/// time as soon as that is enough. Conversations above it are ignored, so one that is
/// dated far ahead does not pull the others with it.
pub(super) fn bump_updated_at(conn: &Connection, id: ConversationId) -> StoreResult<DateTime<Utc>> {
    let updated_at = conn
        .prepare_cached(
            "UPDATE conversations SET updated_at = CASE
                 WHEN updated_at <= ?2 THEN ?2
                 ELSE MAX(?2, 1 + COALESCE((
                     SELECT MAX(other.updated_at) FROM conversations AS other
                     WHERE other.pinned = conversations.pinned
                       AND other.updated_at <= conversations.updated_at
                       AND other.id <> conversations.id
                 ), 0))
             END
             WHERE id = ?1
             RETURNING updated_at",
        )?
        .query_row(params![id.to_string(), to_micros(Utc::now())], |r| r.get(0))?;
    from_micros("conversation updated_at", updated_at)
}

pub(super) fn expect_one(
    changed: usize,
    entity: &'static str,
    id: impl ToString,
) -> StoreResult<()> {
    if changed == 0 {
        Err(StoreError::not_found(entity, id))
    } else {
        Ok(())
    }
}

/// Ensures `parent_id` is not `message_id` itself, exists in `messages`, and
/// belongs to `conversation_id`.
pub(crate) fn validate_parent_in_conversation(
    conn: &Connection,
    conversation_id: ConversationId,
    message_id: MessageId,
    parent_id: MessageId,
) -> StoreResult<()> {
    if parent_id == message_id {
        return Err(StoreError::Core(CoreError::CycleDetected(message_id)));
    }
    let parent_conv: Option<String> = conn
        .prepare_cached("SELECT conversation_id FROM messages WHERE id = ?1")?
        .query_row(params![parent_id.to_string()], |r| r.get(0))
        .optional()?;
    match parent_conv {
        None => Err(StoreError::Core(CoreError::ParentNotFound(parent_id))),
        Some(actual_str) => {
            let actual: ConversationId = parse_id("message conversation", &actual_str)?;
            if actual != conversation_id {
                Err(StoreError::Core(CoreError::ConversationMismatch {
                    message_id: parent_id,
                    expected: conversation_id,
                    actual,
                }))
            } else {
                Ok(())
            }
        }
    }
}

/// Ensures `message_id` exists in `messages` and belongs to `conversation_id`.
pub(super) fn validate_message_in_conversation(
    conn: &Connection,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> StoreResult<()> {
    let msg_conv: Option<String> = conn
        .prepare_cached("SELECT conversation_id FROM messages WHERE id = ?1")?
        .query_row(params![message_id.to_string()], |r| r.get(0))
        .optional()?;
    match msg_conv {
        None => Err(StoreError::Core(CoreError::MessageNotFound(message_id))),
        Some(actual_str) => {
            let actual: ConversationId = parse_id("message conversation", &actual_str)?;
            if actual != conversation_id {
                Err(StoreError::Core(CoreError::ConversationMismatch {
                    message_id,
                    expected: conversation_id,
                    actual,
                }))
            } else {
                Ok(())
            }
        }
    }
}
