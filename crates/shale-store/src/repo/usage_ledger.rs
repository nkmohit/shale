//! Usage ledger: one row per chat reply (including its tool rounds) or other billed
//! request, kept after its chat is deleted.
//!
//! Rows hold only source, provider, model, time, token counts, and cost. They
//! carry no reference to a conversation, message, or Arena session. Those rows
//! point at the ledger instead, so deleting one removes the only link.

use std::collections::BTreeMap;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use shale_core::{ArenaSession, MessageId, UsageRecord, UsageSource};

use crate::db::Store;
use crate::error::StoreResult;

use super::messages::usage_columns;
use super::{enum_to_string, parse_json, to_micros};

/// `messages.usage_ledger_id` value for usage that must not add a ledger row:
/// another row already covers it, or it was imported and this installation may
/// not have spent it. Real ledger ids start at 1.
const COUNTED_ELSEWHERE: i64 = 0;

impl Store {
    /// Records a billed request that has no message or Arena row of its own
    /// (Quick Ask, titles, compaction).
    pub fn record_usage(&self, record: &UsageRecord) -> StoreResult<()> {
        self.with_conn(|conn| insert_entry(conn, record).map(|_| ()))
    }
}

fn insert_entry(conn: &Connection, record: &UsageRecord) -> StoreResult<i64> {
    let (input, output, reasoning, cached, cache_creation) = usage_columns(Some(&record.usage));
    conn.prepare_cached(
        "INSERT INTO usage_ledger (source, provider_id, model_id, occurred_at, input_tokens,
             output_tokens, reasoning_tokens, cached_tokens, cache_creation_tokens, cost_usd)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?
    .execute(params![
        enum_to_string(&record.source)?,
        enum_to_string(&record.provider_kind)?,
        record.model_id,
        to_micros(record.occurred_at),
        input,
        output,
        reasoning,
        cached,
        cache_creation,
        valid_cost(record.cost_usd),
    ])?;
    Ok(conn.last_insert_rowid())
}

fn valid_cost(cost_usd: Option<f64>) -> Option<f64> {
    cost_usd.filter(|usd| usd.is_finite() && *usd >= 0.0)
}

/// Brings the ledger in line with a message row that was just written.
///
/// The first write that carries usage adds an entry, and later writes correct
/// that same entry, so a message is never counted twice. Clearing a message's
/// usage leaves its entry alone because the money was still spent.
pub(super) fn sync_message_usage_tx(conn: &Connection, id: MessageId) -> StoreResult<()> {
    let id = id.to_string();
    let linked: Option<Option<i64>> = conn
        .prepare_cached(
            "SELECT usage_ledger_id FROM messages
             WHERE id = ?1 AND usage_input_tokens IS NOT NULL
               AND provider_id IS NOT NULL AND model_id IS NOT NULL",
        )?
        .query_row(params![id], |r| r.get(0))
        .optional()?;
    let ledger_id = match linked {
        None | Some(Some(COUNTED_ELSEWHERE)) => return Ok(()),
        Some(Some(_)) => {
            conn.prepare_cached(
                "UPDATE usage_ledger
                 SET provider_id = m.provider_id, model_id = m.model_id,
                     input_tokens = m.usage_input_tokens,
                     output_tokens = COALESCE(m.usage_output_tokens, 0),
                     reasoning_tokens = COALESCE(m.usage_reasoning_tokens, 0),
                     cached_tokens = COALESCE(m.usage_cached_tokens, 0),
                     cache_creation_tokens = COALESCE(m.usage_cache_creation_tokens, 0),
                     request_count = CASE WHEN json_valid(m.tool_calls_json) AND json_array_length(m.tool_calls_json) > 0
                          THEN (SELECT MAX(COALESCE(json_extract(call.value, '$.round_index'), 0))
                                FROM json_each(m.tool_calls_json) call)
                               + 1 + (m.status IN ('complete', 'ended_early'))
                          ELSE 1 END
                 FROM messages m
                 WHERE m.id = ?1 AND usage_ledger.id = m.usage_ledger_id",
            )?
            .execute(params![id])?;
            return Ok(());
        }
        Some(None) => {
            conn.prepare_cached(
                "INSERT INTO usage_ledger (source, provider_id, model_id, occurred_at,
                     input_tokens, output_tokens, reasoning_tokens, cached_tokens,
                     cache_creation_tokens, request_count)
                 SELECT 'chat', provider_id, model_id, MIN(created_at, ?2), usage_input_tokens,
                     COALESCE(usage_output_tokens, 0), COALESCE(usage_reasoning_tokens, 0),
                     COALESCE(usage_cached_tokens, 0),
                     COALESCE(usage_cache_creation_tokens, 0),
                     CASE WHEN json_valid(tool_calls_json) AND json_array_length(tool_calls_json) > 0
                          THEN (SELECT MAX(COALESCE(json_extract(call.value, '$.round_index'), 0))
                                FROM json_each(tool_calls_json) call)
                               + 1 + (status IN ('complete', 'ended_early'))
                          ELSE 1 END
                 FROM messages WHERE id = ?1",
            )?
            .execute(params![id, to_micros(Utc::now())])?;
            conn.last_insert_rowid()
        }
    };
    set_message_link(conn, &id, ledger_id)
}

fn set_message_link(conn: &Connection, message_id: &str, ledger_id: i64) -> StoreResult<()> {
    conn.prepare_cached("UPDATE messages SET usage_ledger_id = ?2 WHERE id = ?1")?
        .execute(params![message_id, ledger_id])?;
    Ok(())
}

/// Marks a message whose displayed usage must not be added to the ledger, such
/// as a promoted Quick Ask answer or an imported message.
pub(super) fn mark_message_usage_counted_tx(conn: &Connection, id: MessageId) -> StoreResult<()> {
    set_message_link(conn, &id.to_string(), COUNTED_ELSEWHERE)
}

/// Like [`mark_message_usage_counted_tx`], for a message that sync changed. Usage
/// that was spent here keeps its entry.
pub(crate) fn mark_received_usage_counted_tx(conn: &Connection, id: &str) -> StoreResult<()> {
    conn.prepare_cached(
        "UPDATE messages SET usage_ledger_id = ?2
         WHERE id = ?1 AND usage_ledger_id IS NULL AND usage_json IS NOT NULL",
    )?
    .execute(params![id, COUNTED_ELSEWHERE])?;
    Ok(())
}

/// Adds or corrects one entry per finished column of a just-saved session.
pub(super) fn sync_arena_usage_tx(conn: &Connection, session: &ArenaSession) -> StoreResult<()> {
    if session.columns.iter().all(|c| c.usage.is_none()) {
        return Ok(());
    }
    let session_id = session.id.to_string();
    let linked_json: String = conn.query_row(
        "SELECT usage_ledger_ids_json FROM arena_sessions WHERE id = ?1",
        params![session_id],
        |r| r.get(0),
    )?;
    let mut linked: BTreeMap<usize, i64> = parse_json("arena usage ledger ids", &linked_json)?;
    let already_linked = linked.len();

    for (index, column) in session.columns.iter().enumerate() {
        let Some(usage) = column.usage.filter(|_| !column.model_id.is_empty()) else {
            continue;
        };
        if let Some(&ledger_id) = linked.get(&index) {
            let (input, output, reasoning, cached, cache_creation) = usage_columns(Some(&usage));
            conn.prepare_cached(
                "UPDATE usage_ledger
                 SET input_tokens = ?2, output_tokens = ?3, reasoning_tokens = ?4,
                     cached_tokens = ?5, cache_creation_tokens = ?6, cost_usd = ?7
                 WHERE id = ?1",
            )?
            .execute(params![
                ledger_id,
                input,
                output,
                reasoning,
                cached,
                cache_creation,
                valid_cost(column.cost_usd),
            ])?;
        } else {
            let ledger_id = insert_entry(
                conn,
                &UsageRecord {
                    source: UsageSource::Arena,
                    provider_kind: column.provider_kind,
                    model_id: column.model_id.clone(),
                    occurred_at: session.created_at,
                    usage,
                    cost_usd: column.cost_usd,
                },
            )?;
            linked.insert(index, ledger_id);
        }
    }

    if linked.len() != already_linked {
        conn.execute(
            "UPDATE arena_sessions SET usage_ledger_ids_json = ?2 WHERE id = ?1",
            params![session_id, serde_json::to_string(&linked)?],
        )?;
    }
    Ok(())
}
