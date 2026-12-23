//! Token usage and cost summary analytics across messages and arena runs.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{Row, params};
use shale_core::{
    CostPeriod, CostSummary, ModelCostBreakdown, ProviderKind, TokenUsage,
    estimate_cost_with_images_at, pricing_change_instants,
};

use crate::db::Store;
use crate::error::StoreResult;

use super::arena::ArenaCostColumn;
use super::{enum_from_string, to_micros};

// Generated images are stored in `messages.attachments_json` and
// `arena_sessions.columns_json`. Both queries must stay answerable from an index
// alone (see schema version 10), so that a summary never reads image data.
fn message_cost_sql(price_changes: &[DateTime<Utc>]) -> String {
    let price_period = price_period_sql(price_changes);
    format!(
        "SELECT provider_id, model_id, COUNT(*),
            COALESCE(SUM(usage_input_tokens), 0),
            COALESCE(SUM(usage_output_tokens), 0),
            COALESCE(SUM(usage_reasoning_tokens), 0),
            COALESCE(SUM(usage_cached_tokens), 0),
            COALESCE(SUM(usage_cache_creation_tokens), 0),
            {price_period} AS price_period,
            SUM(generated_images)
     FROM messages
     WHERE usage_input_tokens IS NOT NULL
       AND provider_id IS NOT NULL
       AND model_id IS NOT NULL
       AND created_at >= ?1
     GROUP BY provider_id, model_id, price_period, generated_images > 0"
    )
}

const ARENA_COST_SQL: &str =
    "SELECT cost_columns_json, created_at FROM arena_sessions WHERE created_at >= ?1";

/// Analytics.
impl Store {
    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from the usage recorded on stored messages and arena session columns.
    ///
    /// Messages are priced with [`shale_core::estimate_cost_with_images_at`] at the rates in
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
                        input_tokens: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                        output_tokens: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                        reasoning_tokens: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                        cached_tokens: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                        cache_creation_tokens: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                    };
                    // Any instant in the group's price period selects the same rates.
                    let period = usize::try_from(row.get::<_, i64>(8)?).unwrap_or(0);
                    let priced_at = period
                        .checked_sub(1)
                        .and_then(|index| price_changes.get(index).copied())
                        .unwrap_or(DateTime::<Utc>::MIN_UTC);
                    let images = u64::try_from(row.get::<_, i64>(9)?).unwrap_or(0);
                    // Image and text replies are billed differently, so the query groups
                    // them separately and each group is priced on its own.
                    let cost =
                        estimate_cost_with_images_at(kind, &model, &usage, images, priced_at);
                    record_cost_group(acc, kind, model, count, usage, cost);
                    Ok(())
                };
            let accumulate_arena_row =
                |acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
                 row: &Row<'_>|
                 -> rusqlite::Result<()> {
                    let columns_json: String = row.get(0)?;
                    let Ok(columns) = serde_json::from_str::<Vec<ArenaCostColumn>>(&columns_json)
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
                                estimate_cost_with_images_at(
                                    col.provider_kind,
                                    &col.model_id,
                                    &usage,
                                    col.generated_images,
                                    created_at,
                                )
                            });
                        record_cost_group(acc, col.provider_kind, col.model_id, 1, usage, cost);
                    }
                    Ok(())
                };

            // Every stored timestamp is at or after `i64::MIN`, so that means all time.
            let cutoff_micros = since.map_or(i64::MIN, to_micros);
            let mut msg_stmt = conn.prepare_cached(&message_cost_sql(&price_changes))?;
            let mut msg_rows = msg_stmt.query(params![cutoff_micros])?;
            while let Some(row) = msg_rows.next()? {
                accumulate_message_group(&mut acc, row)?;
            }

            let mut arena_stmt = conn.prepare_cached(ARENA_COST_SQL)?;
            let mut arena_rows = arena_stmt.query(params![cutoff_micros])?;
            while let Some(row) = arena_rows.next()? {
                accumulate_arena_row(&mut acc, row)?;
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::MemorySecretStore;

    #[test]
    fn cost_queries_are_answered_from_indexes_alone() {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
        let message_sql = message_cost_sql(&pricing_change_instants());
        for sql in [message_sql.as_str(), ARENA_COST_SQL] {
            let plan: Vec<String> = store
                .with_conn(|conn| {
                    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let rows = stmt.query_map([0_i64], |row| row.get(3))?;
                    Ok(rows.collect::<Result<_, _>>()?)
                })
                .unwrap();
            assert!(
                plan.iter().any(|step| step.contains("COVERING INDEX")),
                "the table row, which holds image data, would be read: {plan:?}"
            );
        }
    }
}
