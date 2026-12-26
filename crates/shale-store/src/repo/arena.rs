//! Arena session persistence.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{
    ArenaLeaderboard, ArenaLeaderboardBuilder, ArenaSession, ArenaSessionId, ConversationId,
    CoreError, Message, MessageId,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::conversations::{
    conversation_exists_tx, keep_branch_choices_before_insert_tx, move_active_leaf_tx,
};
use super::messages::insert_message_without_spend_tx;
use super::ratings::arena_ratings;
use super::usage_ledger::{arena_attempt_key, sync_arena_usage_tx};
use super::{
    bump_updated_at, from_micros, opt_to_json, parse_id, parse_json, parse_opt_json,
    readable_start, to_micros, validate_parent_in_conversation,
};

/// Arena sessions.
impl Store {
    /// Inserts or replaces an arena session and records finished columns in the
    /// usage ledger.
    pub fn save_arena_session(&self, session: &ArenaSession) -> StoreResult<()> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO arena_sessions (id, prompt, columns_json, winner, winner_blind, created_at, context_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                     prompt = excluded.prompt, columns_json = excluded.columns_json,
                     winner = excluded.winner, winner_blind = excluded.winner_blind,
                     context_json = excluded.context_json",
                params![
                    session.id.to_string(),
                    session.prompt,
                    serde_json::to_string(&session.columns)?,
                    session.winner.map(|w| w as i64),
                    i64::from(session.winner_blind && session.winner.is_some()),
                    to_micros(session.created_at),
                    opt_to_json(&session.context)?,
                ],
            )?;
            sync_arena_usage_tx(tx, session)
        })
    }

    /// Records the winning column of a stored arena session.
    ///
    /// Leaves the stored columns alone, so a pick made while other columns are
    /// still streaming cannot replace their final state with an older snapshot.
    pub fn set_arena_winner(
        &self,
        id: ArenaSessionId,
        column_index: usize,
        blind: bool,
    ) -> StoreResult<()> {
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
                "UPDATE arena_sessions SET winner = ?2, winner_blind = ?3 WHERE id = ?1",
                params![id.to_string(), column_index as i64, i64::from(blind)],
            )?;
            Ok(())
        })
    }

    /// Loads one arena session.
    pub fn load_arena_session(&self, id: ArenaSessionId) -> StoreResult<ArenaSession> {
        self.with_read_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, prompt, columns_json, winner, winner_blind, created_at, context_json FROM arena_sessions WHERE id = ?1",
                    params![id.to_string()],
                    arena_row,
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("arena session", id))?;
            let mut session = arena_from_row(row)?;
            session.ratings = arena_ratings(conn, session.id)?;
            Ok(session)
        })
    }

    /// Lists arena sessions, newest first, up to `limit`.
    ///
    /// A row that cannot be decoded, such as one naming a provider kind this version does not
    /// know, is returned as its own error so that it does not hide the readable ones.
    pub fn list_arena_sessions(&self, limit: usize) -> StoreResult<Vec<StoreResult<ArenaSession>>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, prompt, columns_json, winner, winner_blind, created_at, context_json FROM arena_sessions
                 ORDER BY created_at DESC, id LIMIT ?1",
            )?;
            let mut sessions = stmt
                .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
                    Ok(arena_row(r)
                        .map_err(StoreError::from)
                        .and_then(arena_from_row))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for session in sessions.iter_mut().flatten() {
                session.ratings = arena_ratings(conn, session.id)?;
            }
            Ok(sessions)
        })
    }

    /// Atomically adds the messages of an arena run to its conversation (parents before children)
    /// and, when `active_leaf` is set, makes that message the active one.
    ///
    /// The messages keep their usage for display, but it is not added to the usage ledger: that
    /// spend is already counted from the arena session. Returns the new `updated_at` of the
    /// conversation if messages were added.
    pub fn insert_arena_branches(
        &self,
        conversation_id: ConversationId,
        messages: &[Message],
        active_leaf: Option<MessageId>,
    ) -> StoreResult<Option<DateTime<Utc>>> {
        self.with_tx(|tx| {
            if !conversation_exists_tx(tx, conversation_id)? {
                return Err(StoreError::not_found("conversation", conversation_id));
            }
            keep_branch_choices_before_insert_tx(tx, messages)?;
            for m in messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, conversation_id, m.id, parent_id)?;
                }
                insert_message_without_spend_tx(tx, m)?;
            }
            let updated_at = if messages.is_empty() {
                None
            } else {
                Some(bump_updated_at(tx, conversation_id)?)
            };
            if let Some(leaf) = active_leaf {
                move_active_leaf_tx(tx, conversation_id, Some(leaf))?;
            }
            Ok(updated_at)
        })
    }

    /// Deletes an arena session, keeping its spend in the usage ledger.
    /// Returns `false` if absent.
    pub fn delete_arena_session(&self, id: ArenaSessionId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM arena_sessions WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }

    /// Aggregates persisted voted Arena sessions into per-model standings, Elo ratings,
    /// average TTFT/throughput/cost, and pairwise head-to-head records.
    ///
    /// Streams sessions chronologically (`created_at, id`) one row at a time so memory stays
    /// proportional to the number of distinct models and pairs rather than all stored responses.
    /// Unreadable rows are counted in [`ArenaLeaderboard::skipped_sessions`].
    pub fn arena_leaderboard(&self) -> StoreResult<ArenaLeaderboard> {
        self.with_read_conn(|conn| {
            let mut builder = ArenaLeaderboardBuilder::new();
            visit_arena_sessions(conn, |_prompt, row| {
                match row {
                    Ok(session) => builder.record_session(&session),
                    Err(_) => builder.record_unreadable(),
                }
                Ok(())
            })?;
            Ok(builder.finish())
        })
    }
}

/// Calls `visit` for every arena session, oldest first, with one in memory at a time. A
/// damaged row is passed on as an error with the start of its prompt, so that `visit` can
/// name and skip it.
pub(crate) fn visit_arena_sessions(
    conn: &Connection,
    mut visit: impl FnMut(&str, StoreResult<ArenaSession>) -> StoreResult<()>,
) -> StoreResult<()> {
    let mut statement = conn.prepare(
        "SELECT id, prompt, columns_json, winner, winner_blind, created_at, context_json
         FROM arena_sessions
         ORDER BY created_at, id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let prompt = readable_start(row, 1);
        let run = arena_row(row)
            .map_err(StoreError::from)
            .and_then(arena_from_row);
        visit(&prompt, run)?;
    }
    Ok(())
}

/// Inserts an arena session that was imported. Returns `false` if its id is stored already.
///
/// Its attempts never count as spending here, also when a column is retried later.
pub(crate) fn insert_arena_session_tx(
    conn: &Connection,
    session: &ArenaSession,
) -> StoreResult<bool> {
    // No row of the ledger has the id 0.
    let counted: BTreeMap<usize, i64> = session
        .columns
        .iter()
        .enumerate()
        .flat_map(|(index, column)| {
            let attempts = column.prior_attempts.len() + usize::from(column.usage.is_some());
            (0..attempts).map(move |attempt| (arena_attempt_key(index, attempt), 0))
        })
        .collect();
    let inserted = conn
        .prepare_cached(
            "INSERT INTO arena_sessions
                 (id, prompt, columns_json, winner, winner_blind, created_at, context_json,
                  usage_ledger_ids_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT(id) DO NOTHING",
        )?
        .execute(params![
            session.id.to_string(),
            session.prompt,
            serde_json::to_string(&session.columns)?,
            session.winner.map(|w| w as i64),
            i64::from(session.winner_blind && session.winner.is_some()),
            to_micros(session.created_at),
            opt_to_json(&session.context)?,
            serde_json::to_string(&counted)?,
        ])?;
    Ok(inserted > 0)
}

pub(super) type ArenaRow = (
    String,
    String,
    String,
    Option<i64>,
    i64,
    i64,
    Option<String>,
);

pub(super) fn arena_row(r: &Row<'_>) -> rusqlite::Result<ArenaRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}

/// Builds the session without its ratings, which are in another table.
pub(super) fn arena_from_row(
    (id, prompt, columns, winner, winner_blind, created, context): ArenaRow,
) -> StoreResult<ArenaSession> {
    let winner = winner.and_then(|w| usize::try_from(w).ok());
    Ok(ArenaSession {
        id: parse_id("arena id", &id)?,
        prompt,
        columns: parse_json("arena columns", &columns)?,
        winner,
        winner_blind: winner_blind != 0 && winner.is_some(),
        created_at: from_micros("arena created_at", created)?,
        context: parse_opt_json("arena context", context)?,
        ratings: BTreeMap::new(),
    })
}
