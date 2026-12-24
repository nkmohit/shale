//! Arena session persistence.

use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{ArenaSession, ArenaSessionId, CoreError};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::usage_ledger::sync_arena_usage_tx;
use super::{from_micros, parse_id, parse_json, readable_start, to_micros};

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
            arena_from_row(row)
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
            rows.into_iter().map(arena_from_row).collect()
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

/// Calls `visit` for every arena session, oldest first, with one in memory at a time. A
/// damaged row is passed on as an error with the start of its prompt, so that `visit` can
/// name and skip it.
pub(crate) fn visit_arena_sessions(
    conn: &Connection,
    mut visit: impl FnMut(&str, StoreResult<ArenaSession>) -> StoreResult<()>,
) -> StoreResult<()> {
    let mut statement = conn.prepare(
        "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions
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

/// Inserts an arena session. Returns `false` if its id is stored already.
pub(crate) fn insert_arena_session_tx(
    conn: &Connection,
    session: &ArenaSession,
) -> StoreResult<bool> {
    let inserted = conn
        .prepare_cached(
            "INSERT INTO arena_sessions (id, prompt, columns_json, winner, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(id) DO NOTHING",
        )?
        .execute(params![
            session.id.to_string(),
            session.prompt,
            serde_json::to_string(&session.columns)?,
            session.winner.map(|w| w as i64),
            to_micros(session.created_at),
        ])?;
    Ok(inserted > 0)
}

type ArenaRow = (String, String, String, Option<i64>, i64);

fn arena_row(r: &Row<'_>) -> rusqlite::Result<ArenaRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

fn arena_from_row((id, prompt, columns, winner, created): ArenaRow) -> StoreResult<ArenaSession> {
    Ok(ArenaSession {
        id: parse_id("arena id", &id)?,
        prompt,
        columns: parse_json("arena columns", &columns)?,
        winner: winner.and_then(|w| usize::try_from(w).ok()),
        created_at: from_micros("arena created_at", created)?,
    })
}
