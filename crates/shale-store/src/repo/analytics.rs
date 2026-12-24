//! Token usage and cost summary analytics across messages and arena runs.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{Row, params};
use shale_core::{
    ArenaColumn, CostPeriod, CostSummary, ModelCostBreakdown, ProviderKind, TokenUsage,
    estimate_cost_for_model_at, pricing_change_instants,
};

use crate::db::Store;
use crate::error::StoreResult;

use super::{enum_from_string, to_micros};

/// Analytics.
impl Store {
    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from the usage recorded on stored messages and arena session columns.
    ///
    /// Messages are priced with [`shale_core::estimate_cost_for_model_at`] at the rates in
    /// effect when they were created. Arena columns use their recorded `cost_usd` when
    /// finite and non-negative, falling back to the rates at session creation. Models without
    /// known pricing contribute tokens and increment `unpriced_requests` instead
    /// of silently counting as `$0.00`.
    pub fn compute_cost_summary(&self) -> StoreResult<CostSummary> {
        self.compute_cost_summary_since(None)
    }

    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// for a [`CostPeriod`] evaluated relative to `now`.
    pub fn compute_cost_summary_for_period(
        &self,
        period: CostPeriod,
        now: DateTime<Utc>,
    ) -> StoreResult<CostSummary> {
        self.compute_cost_summary_since(period.since(now))
    }

    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from stored messages and arena sessions created at or after `since` (or
    /// all time when `since` is `None`).
    pub fn compute_cost_summary_since(
        &self,
        since: Option<DateTime<Utc>>,
    ) -> StoreResult<CostSummary> {
        let price_changes = pricing_change_instants();
        let price_period = price_period_sql(&price_changes);
        self.with_read_snapshot(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            let accumulate_message_group =
                |acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
                 row: &Row<'_>|
                 -> rusqlite::Result<()> {
                    let provider: String = row.get(0)?;
                    let model: String = row.get(1)?;
                    let count = u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0);
                    if count == 0 {
                        return Ok(());
                    }
                    let Ok(kind) = enum_from_string::<ProviderKind>("message provider", &provider)
                    else {
                        return Ok(());
                    };
                    let usage = TokenUsage {
                        input_tokens: token_total(row, 3)?,
                        output_tokens: token_total(row, 4)?,
                        reasoning_tokens: token_total(row, 5)?,
                        cached_tokens: token_total(row, 6)?,
                        cache_creation_tokens: token_total(row, 7)?,
                    };
                    // Any instant in the group's price period selects the same rates.
                    let period = usize::try_from(row.get::<_, i64>(8)?).unwrap_or(0);
                    let priced_at = period
                        .checked_sub(1)
                        .and_then(|index| price_changes.get(index).copied())
                        .unwrap_or(DateTime::<Utc>::MIN_UTC);
                    let cost = estimate_cost_for_model_at(kind, &model, &usage, priced_at);
                    record_cost_group(acc, kind, model, count, usage, cost);
                    Ok(())
                };
            let accumulate_arena_row =
                |acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
                 row: &Row<'_>|
                 -> rusqlite::Result<()> {
                    let columns_json: String = row.get(0)?;
                    let Ok(columns) = serde_json::from_str::<Vec<ArenaColumn>>(&columns_json)
                    else {
                        return Ok(());
                    };
                    let created_at = DateTime::from_timestamp_micros(row.get(1)?)
                        .unwrap_or(DateTime::<Utc>::MIN_UTC);
                    for col in columns {
                        let Some(usage) = col.usage else {
                            continue;
                        };
                        if col.model_id.is_empty() {
                            continue;
                        }
                        let cost = col
                            .cost_usd
                            .filter(|usd| usd.is_finite() && *usd >= 0.0)
                            .or_else(|| {
                                estimate_cost_for_model_at(
                                    col.provider_kind,
                                    &col.model_id,
                                    &usage,
                                    created_at,
                                )
                            });
                        record_cost_group(acc, col.provider_kind, col.model_id, 1, usage, cost);
                    }
                    Ok(())
                };

            if let Some(cutoff) = since {
                let cutoff_micros = to_micros(cutoff);
                let mut msg_stmt = conn.prepare_cached(&format!(
                    "SELECT provider_id, model_id, COUNT(*),
                            TOTAL(usage_input_tokens),
                            TOTAL(usage_output_tokens),
                            TOTAL(usage_reasoning_tokens),
                            TOTAL(usage_cached_tokens),
                            TOTAL(usage_cache_creation_tokens),
                            {price_period} AS price_period
                     FROM messages
                     WHERE usage_input_tokens IS NOT NULL
                       AND provider_id IS NOT NULL
                       AND model_id IS NOT NULL
                       AND created_at >= ?1
                     GROUP BY provider_id, model_id, price_period",
                ))?;
                let mut msg_rows = msg_stmt.query(params![cutoff_micros])?;
                while let Some(row) = msg_rows.next()? {
                    accumulate_message_group(&mut acc, row)?;
                }

                let mut arena_stmt = conn.prepare_cached(
                    "SELECT columns_json, created_at FROM arena_sessions WHERE created_at >= ?1",
                )?;
                let mut arena_rows = arena_stmt.query(params![cutoff_micros])?;
                while let Some(row) = arena_rows.next()? {
                    accumulate_arena_row(&mut acc, row)?;
                }
            } else {
                let mut msg_stmt = conn.prepare_cached(&format!(
                    "SELECT provider_id, model_id, COUNT(*),
                            TOTAL(usage_input_tokens),
                            TOTAL(usage_output_tokens),
                            TOTAL(usage_reasoning_tokens),
                            TOTAL(usage_cached_tokens),
                            TOTAL(usage_cache_creation_tokens),
                            {price_period} AS price_period
                     FROM messages
                     WHERE usage_input_tokens IS NOT NULL
                       AND provider_id IS NOT NULL
                       AND model_id IS NOT NULL
                     GROUP BY provider_id, model_id, price_period",
                ))?;
                let mut msg_rows = msg_stmt.query([])?;
                while let Some(row) = msg_rows.next()? {
                    accumulate_message_group(&mut acc, row)?;
                }

                let mut arena_stmt =
                    conn.prepare_cached("SELECT columns_json, created_at FROM arena_sessions")?;
                let mut arena_rows = arena_stmt.query([])?;
                while let Some(row) = arena_rows.next()? {
                    accumulate_arena_row(&mut acc, row)?;
                }
            }
            let breakdowns = acc
                .into_iter()
                .map(
                    |(
                        (provider_kind, model_id),
                        (request_count, unpriced_requests, usage, cost_usd),
                    )| {
                        ModelCostBreakdown {
                            provider_kind,
                            model_id,
                            request_count,
                            unpriced_requests,
                            usage,
                            cost_usd,
                        }
                    },
                )
                .collect();
            Ok(CostSummary::from_breakdowns(breakdowns))
        })
    }
}

/// Reads a `TOTAL(...)` token column.
///
/// SQLite's `SUM` over integers fails with "integer overflow", so a few absurd
/// counts (for example from an edited import file) would make every summary fail.
/// `TOTAL` adds as floating point and never fails. It is exact up to 2^53 tokens,
/// and the cast saturates negative and oversized totals.
fn token_total(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    Ok(row.get::<_, f64>(column)? as u64)
}

/// SQL expression numbering the price period of a message: 0 before the first price
/// change, 1 from the first change on, and so forth. Only integers are interpolated.
fn price_period_sql(price_changes: &[DateTime<Utc>]) -> String {
    if price_changes.is_empty() {
        return "0".to_owned();
    }
    price_changes
        .iter()
        .map(|&change| format!("(created_at >= {})", to_micros(change)))
        .collect::<Vec<_>>()
        .join(" + ")
}

fn record_cost_group(
    acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
    kind: ProviderKind,
    model: String,
    request_count: u64,
    usage: TokenUsage,
    cost: Option<f64>,
) {
    let entry = acc.entry((kind, model)).or_default();
    entry.0 = entry.0.saturating_add(request_count);
    match cost {
        Some(usd) => entry.3 += usd,
        None => entry.1 = entry.1.saturating_add(request_count),
    }
    entry.2 += usage;
}
