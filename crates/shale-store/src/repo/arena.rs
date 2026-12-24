//! Arena session persistence.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Row, params};
use shale_core::{ArenaSession, ArenaSessionId, CoreError};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::ratings::arena_ratings;
use super::usage_ledger::sync_arena_usage_tx;
use super::{from_micros, parse_id, parse_json, to_micros};

/// Arena sessions.
impl Store {
    /// Inserts or replaces an arena session and records finished columns in the
    /// usage ledger.
    pub fn save_arena_session(&self, session: &ArenaSession) -> StoreResult<()> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO arena_sessions (id, prompt, columns_json, winner, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                     prompt = excluded.prompt, columns_json = excluded.columns_json,
                     winner = excluded.winner",
                params![
                    session.id.to_string(),
                    session.prompt,
                    serde_json::to_string(&session.columns)?,
                    session.winner.map(|w| w as i64),
                    to_micros(session.created_at),
                ],
            )?;
            sync_arena_usage_tx(tx, session)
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
                    "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions WHERE id = ?1",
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
    pub fn list_arena_sessions(&self, limit: usize) -> StoreResult<Vec<ArenaSession>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions
                 ORDER BY created_at DESC, id LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], arena_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|row| {
                    let mut session = arena_from_row(row)?;
                    session.ratings = arena_ratings(conn, session.id)?;
                    Ok(session)
                })
                .collect()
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
}

type ArenaRow = (String, String, String, Option<i64>, i64);

fn arena_row(r: &Row<'_>) -> rusqlite::Result<ArenaRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

/// Builds the session without its ratings, which are in another table.
fn arena_from_row((id, prompt, columns, winner, created): ArenaRow) -> StoreResult<ArenaSession> {
    Ok(ArenaSession {
        id: parse_id("arena id", &id)?,
        prompt,
        columns: parse_json("arena columns", &columns)?,
        winner: winner.and_then(|w| usize::try_from(w).ok()),
        created_at: from_micros("arena created_at", created)?,
        ratings: BTreeMap::new(),
    })
}
