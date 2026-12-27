//! The user's ratings of chat replies and Arena columns.
//!
//! They leave this database only in a per-chat Shale JSON export (which
//! round-trips on import) or a full database backup; portable Library exports
//! (`.shalelibrary`) intentionally omit them.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, params};
use shale_core::{
    ArenaSessionId, ConversationId, CostPeriod, MessageId, ModelRatings, ProviderKind, RatedReply,
    ReplyRating, Thumb,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::{enum_from_string, parse_id, to_micros};

const fn thumb_to_sql(thumb: Thumb) -> i64 {
    match thumb {
        Thumb::Up => 1,
        Thumb::Down => -1,
    }
}

/// The table only admits `1` and `-1`.
fn rating_from_sql(rating: i64, note: Option<String>) -> ReplyRating {
    ReplyRating {
        thumb: if rating > 0 { Thumb::Up } else { Thumb::Down },
        note,
    }
}

/// Ratings.
impl Store {
    /// Stores the user's rating of a finished reply, replacing any earlier one.
    /// `None` takes the rating back, and does nothing if there is none.
    ///
    /// Fails with [`StoreError::NotFound`] if there is no such finished reply from a
    /// known model.
    pub fn set_reply_rating(
        &self,
        reply: RatedReply,
        rating: Option<&ReplyRating>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| match (reply, rating) {
            (RatedReply::Message { message_id, .. }, None) => {
                conn.execute(
                    "DELETE FROM reply_ratings WHERE message_id = ?1",
                    params![message_id.to_string()],
                )?;
                Ok(())
            }
            (
                RatedReply::ArenaColumn {
                    session_id,
                    column_index,
                },
                None,
            ) => {
                conn.execute(
                    "DELETE FROM reply_ratings WHERE arena_session_id = ?1 AND arena_column = ?2",
                    params![session_id.to_string(), column_index as i64],
                )?;
                Ok(())
            }
            (
                RatedReply::Message {
                    conversation_id,
                    message_id,
                },
                Some(rating),
            ) => {
                let stored = conn.execute(
                    "INSERT INTO reply_ratings (message_id, conversation_id, provider_id,
                         model_id, replied_at, rating, note)
                     SELECT id, conversation_id, provider_id, model_id, created_at, ?3, ?4
                     FROM messages
                     WHERE id = ?1 AND conversation_id = ?2 AND role = 'assistant'
                       AND status NOT IN ('pending', 'streaming')
                       AND provider_id IS NOT NULL AND model_id IS NOT NULL
                     ON CONFLICT(message_id) DO UPDATE SET
                         provider_id = excluded.provider_id, model_id = excluded.model_id,
                         rating = excluded.rating, note = excluded.note",
                    params![
                        message_id.to_string(),
                        conversation_id.to_string(),
                        thumb_to_sql(rating.thumb),
                        rating.note,
                    ],
                )?;
                if stored == 0 {
                    return Err(StoreError::not_found("finished reply", message_id));
                }
                Ok(())
            }
            (
                RatedReply::ArenaColumn {
                    session_id,
                    column_index,
                },
                Some(rating),
            ) => {
                let stored = conn.execute(
                    "INSERT INTO reply_ratings (arena_session_id, arena_column, provider_id,
                         model_id, replied_at, rating, note)
                     SELECT s.id, col.key, json_extract(col.value, '$.provider_kind'),
                            json_extract(col.value, '$.model_id'), s.created_at, ?3, ?4
                     FROM arena_sessions s, json_each(s.columns_json) col
                     WHERE s.id = ?1 AND col.key = ?2
                       AND json_extract(col.value, '$.status.status')
                           NOT IN ('pending', 'streaming')
                     ON CONFLICT(arena_session_id, arena_column) DO UPDATE SET
                         provider_id = excluded.provider_id, model_id = excluded.model_id,
                         rating = excluded.rating, note = excluded.note",
                    params![
                        session_id.to_string(),
                        column_index as i64,
                        thumb_to_sql(rating.thumb),
                        rating.note,
                    ],
                )?;
                if stored == 0 {
                    return Err(StoreError::not_found("finished Arena column", session_id));
                }
                Ok(())
            }
        })
    }

    /// Counts thumbs up and down per provider and model for the replies written in
    /// `period`, evaluated relative to `now`. Most rated models come first.
    ///
    /// Reads only the index over the ratings, so its cost depends on the number of
    /// ratings and not on the number of messages.
    pub fn rating_summary(
        &self,
        period: CostPeriod,
        now: DateTime<Utc>,
    ) -> StoreResult<Vec<ModelRatings>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT provider_id, model_id, COUNT(*) FILTER (WHERE rating > 0),
                        COUNT(*) FILTER (WHERE rating < 0)
                 FROM reply_ratings
                 WHERE replied_at >= ?1
                 GROUP BY provider_id, model_id
                 ORDER BY COUNT(*) DESC, provider_id, model_id",
            )?;
            let mut rows = stmt.query(params![period.since(now).map_or(i64::MIN, to_micros)])?;
            let mut summary = Vec::new();
            while let Some(row) = rows.next()? {
                let provider: String = row.get(0)?;
                // Written by a newer version that knows more providers.
                let Ok(provider_kind) =
                    enum_from_string::<ProviderKind>("rating provider", &provider)
                else {
                    continue;
                };
                summary.push(ModelRatings {
                    provider_kind,
                    model_id: row.get(1)?,
                    up: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    down: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                });
            }
            Ok(summary)
        })
    }
}

/// Persists a reply rating for an already-inserted finished assistant message
/// inside `tx`. Returns `true` if a rating row was persisted, or `false` if the
/// message cannot hold a rating and was skipped silently.
pub(crate) fn insert_message_rating_tx(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    rating: &ReplyRating,
) -> StoreResult<bool> {
    let inserted = tx
        .prepare_cached(
            "INSERT INTO reply_ratings (message_id, conversation_id, provider_id,
                 model_id, replied_at, rating, note)
             SELECT id, conversation_id, provider_id, model_id, created_at, ?3, ?4
             FROM messages
             WHERE id = ?1 AND conversation_id = ?2 AND role = 'assistant'
               AND status NOT IN ('pending', 'streaming')
               AND provider_id IS NOT NULL AND model_id IS NOT NULL AND model_id <> ''
             ON CONFLICT(message_id) DO UPDATE SET
                 provider_id = excluded.provider_id, model_id = excluded.model_id,
                 rating = excluded.rating, note = excluded.note",
        )?
        .execute(params![
            message_id.to_string(),
            conversation_id.to_string(),
            thumb_to_sql(rating.thumb),
            rating.note,
        ])?;
    Ok(inserted > 0)
}

/// Loads the ratings of every message in a conversation.
pub(super) fn conversation_ratings(
    conn: &Connection,
    id: ConversationId,
) -> StoreResult<Vec<(MessageId, ReplyRating)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT message_id, rating, note FROM reply_ratings WHERE conversation_id = ?1",
    )?;
    let mut rows = stmt.query(params![id.to_string()])?;
    let mut ratings = Vec::new();
    while let Some(row) = rows.next()? {
        let message_id = parse_id("rated message", &row.get::<_, String>(0)?)?;
        ratings.push((message_id, rating_from_sql(row.get(1)?, row.get(2)?)));
    }
    Ok(ratings)
}

/// Loads the ratings of an Arena session by column index.
pub(super) fn arena_ratings(
    conn: &Connection,
    session_id: ArenaSessionId,
) -> StoreResult<BTreeMap<usize, ReplyRating>> {
    let mut stmt = conn.prepare_cached(
        "SELECT arena_column, rating, note FROM reply_ratings WHERE arena_session_id = ?1",
    )?;
    let mut rows = stmt.query(params![session_id.to_string()])?;
    let mut ratings = BTreeMap::new();
    while let Some(row) = rows.next()? {
        if let Ok(column_index) = usize::try_from(row.get::<_, i64>(0)?) {
            ratings.insert(column_index, rating_from_sql(row.get(1)?, row.get(2)?));
        }
    }
    Ok(ratings)
}
