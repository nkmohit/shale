//! Arena session persistence.

use rusqlite::{OptionalExtension, Row, params};
use shale_core::{ArenaSession, ArenaSessionId, ConversationId, CoreError, Message, MessageId};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::conversations::conversation_exists_tx;
use super::messages::insert_message_tx;
use super::{
    bump_updated_at, from_micros, opt_to_json, parse_id, parse_json, parse_opt_json, to_micros,
    validate_message_in_conversation, validate_parent_in_conversation,
};

/// Arena sessions.
impl Store {
    /// Inserts or replaces an arena session.
    pub fn save_arena_session(&self, session: &ArenaSession) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO arena_sessions (id, prompt, columns_json, winner, created_at, context_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                     prompt = excluded.prompt, columns_json = excluded.columns_json,
                     winner = excluded.winner, context_json = excluded.context_json",
                params![
                    session.id.to_string(),
                    session.prompt,
                    serde_json::to_string(&session.columns)?,
                    session.winner.map(|w| w as i64),
                    to_micros(session.created_at),
                    opt_to_json(&session.context)?,
                ],
            )?;
            Ok(())
        })
    }

    /// Records the winning column of a stored arena session.
    ///
    /// Leaves the stored columns alone, so a pick made while other columns are
    /// still streaming cannot replace their final state with an older snapshot.
    pub fn set_arena_winner(&self, id: ArenaSessionId, column_index: usize) -> StoreResult<()> {
        self.with_tx(|tx| {
            let column_count: usize = tx
                .query_row(
                    "SELECT json_array_length(columns_json) FROM arena_sessions WHERE id = ?1",
                    params![id.to_string()],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("arena session", id))?
                .try_into()
                .unwrap_or(0);
            if column_index >= column_count {
                return Err(CoreError::InvalidArenaConfig(format!(
                    "winner index {column_index} out of bounds for {column_count} columns"
                ))
                .into());
            }
            tx.execute(
                "UPDATE arena_sessions SET winner = ?2 WHERE id = ?1",
                params![id.to_string(), column_index as i64],
            )?;
            Ok(())
        })
    }

    /// Loads one arena session.
    pub fn load_arena_session(&self, id: ArenaSessionId) -> StoreResult<ArenaSession> {
        self.with_read_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, prompt, columns_json, winner, created_at, context_json FROM arena_sessions WHERE id = ?1",
                    params![id.to_string()],
                    arena_row,
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("arena session", id))?;
            arena_from_row(row)
        })
    }

    /// Lists arena sessions, newest first, up to `limit`.
    pub fn list_arena_sessions(&self, limit: usize) -> StoreResult<Vec<ArenaSession>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, prompt, columns_json, winner, created_at, context_json FROM arena_sessions
                 ORDER BY created_at DESC, id LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], arena_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(arena_from_row).collect()
        })
    }

    /// Atomically adds the messages of an arena run to its conversation (parents before children)
    /// and, when `active_leaf` is set, makes that message the active one.
    ///
    /// The messages keep their usage for display, but not in the `usage_*` columns that cost
    /// analytics sums: that spend is already counted from the arena session.
    pub fn insert_arena_branches(
        &self,
        conversation_id: ConversationId,
        messages: &[Message],
        active_leaf: Option<MessageId>,
    ) -> StoreResult<()> {
        self.with_tx(|tx| {
            if !conversation_exists_tx(tx, conversation_id)? {
                return Err(StoreError::not_found("conversation", conversation_id));
            }
            for m in messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, conversation_id, m.id, parent_id)?;
                }
                insert_message_tx(tx, m)?;
                tx.prepare_cached(
                    "UPDATE messages SET usage_input_tokens = NULL, usage_output_tokens = NULL,
                         usage_reasoning_tokens = NULL, usage_cached_tokens = NULL,
                         usage_cache_creation_tokens = NULL
                     WHERE id = ?1",
                )?
                .execute(params![m.id.to_string()])?;
                bump_updated_at(tx, conversation_id, m.created_at)?;
            }
            if let Some(leaf) = active_leaf {
                validate_message_in_conversation(tx, conversation_id, leaf)?;
                tx.execute(
                    "UPDATE conversations SET active_leaf = ?2 WHERE id = ?1",
                    params![conversation_id.to_string(), leaf.to_string()],
                )?;
            }
            Ok(())
        })
    }

    /// Deletes an arena session. Returns `false` if absent.
    pub fn delete_arena_session(&self, id: ArenaSessionId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM arena_sessions WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }
}

type ArenaRow = (String, String, String, Option<i64>, i64, Option<String>);

fn arena_row(r: &Row<'_>) -> rusqlite::Result<ArenaRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

fn arena_from_row(
    (id, prompt, columns, winner, created, context): ArenaRow,
) -> StoreResult<ArenaSession> {
    Ok(ArenaSession {
        id: parse_id("arena id", &id)?,
        prompt,
        columns: parse_json("arena columns", &columns)?,
        winner: winner.and_then(|w| usize::try_from(w).ok()),
        created_at: from_micros("arena created_at", created)?,
        context: parse_opt_json("arena context", context)?,
    })
}
