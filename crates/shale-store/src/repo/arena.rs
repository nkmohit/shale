//! Arena session persistence.

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use shale_core::{ArenaColumn, ArenaSession, ArenaSessionId, ProviderKind, TokenUsage};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::{from_micros, parse_id, parse_json, to_micros};

/// The billing fields of an [`ArenaColumn`], stored in `cost_columns_json` so that
/// cost summaries never read the generated images held in `columns_json`.
#[derive(Serialize, Deserialize)]
pub(super) struct ArenaCostColumn {
    pub(super) provider_kind: ProviderKind,
    pub(super) model_id: String,
    pub(super) usage: Option<TokenUsage>,
    pub(super) cost_usd: Option<f64>,
    pub(super) generated_images: u64,
}

impl From<&ArenaColumn> for ArenaCostColumn {
    fn from(column: &ArenaColumn) -> Self {
        Self {
            provider_kind: column.provider_kind,
            model_id: column.model_id.clone(),
            usage: column.usage,
            cost_usd: column.cost_usd,
            generated_images: column.generated_image_count(),
        }
    }
}

/// Arena sessions.
impl Store {
    /// Inserts or replaces an arena session.
    pub fn save_arena_session(&self, session: &ArenaSession) -> StoreResult<()> {
        let cost_columns: Vec<ArenaCostColumn> = session.columns.iter().map(Into::into).collect();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO arena_sessions
                     (id, prompt, columns_json, winner, created_at, cost_columns_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                     prompt = excluded.prompt, columns_json = excluded.columns_json,
                     winner = excluded.winner, cost_columns_json = excluded.cost_columns_json",
                params![
                    session.id.to_string(),
                    session.prompt,
                    serde_json::to_string(&session.columns)?,
                    session.winner.map(|w| w as i64),
                    to_micros(session.created_at),
                    serde_json::to_string(&cost_columns)?,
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
