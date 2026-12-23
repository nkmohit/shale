//! Arena session persistence.

use rusqlite::{OptionalExtension, Row, params};
use shale_core::{ArenaSession, ArenaSessionId};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::{from_micros, parse_id, parse_json, to_micros};

/// Arena sessions.
impl Store {
    /// Inserts or replaces an arena session.
    pub fn save_arena_session(&self, session: &ArenaSession) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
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
    ///
    /// A row that cannot be decoded, such as one naming a provider kind this version does not
    /// know, is returned as its own error so that it does not hide the readable ones.
    pub fn list_arena_sessions(&self, limit: usize) -> StoreResult<Vec<StoreResult<ArenaSession>>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions
                 ORDER BY created_at DESC, id LIMIT ?1",
            )?;
            let sessions = stmt
                .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
                    Ok(arena_row(r)
                        .map_err(StoreError::from)
                        .and_then(arena_from_row))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(sessions)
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
