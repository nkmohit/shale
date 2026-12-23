//! Token usage and cost summary analytics over the usage ledger.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::params;
use shale_core::{
    CostPeriod, CostSummary, ModelCostBreakdown, ProviderKind, TokenUsage,
    estimate_cost_for_model_at, pricing_change_instants,
};

use crate::db::Store;
use crate::error::StoreResult;

use super::{enum_from_string, to_micros};

/// Analytics.
impl Store {
    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from the usage ledger, which covers chats, Arena, Quick Ask, titles, and
    /// compaction, including those whose conversation has since been deleted.
    ///
    /// Entries with a recorded `cost_usd` use it; the rest are priced with
    /// [`shale_core::estimate_cost_for_model_at`] at the rates in effect when they
    /// occurred. Models without known pricing contribute tokens and increment
    /// `unpriced_requests` instead of silently counting as `$0.00`.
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
    /// from ledger entries at or after `since` (or all time when `since` is
    /// `None`).
    pub fn compute_cost_summary_since(
        &self,
        since: Option<DateTime<Utc>>,
    ) -> StoreResult<CostSummary> {
        let price_changes = pricing_change_instants();
        let price_period = price_period_sql(&price_changes);
        self.with_read_conn(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            // Rows with and without a recorded cost are grouped separately
            // because only the latter are priced from their token counts, and
            // each price period is summed on its own because its rates differ.
            // `TOTAL` is used because `SUM` fails the whole query when integers
            // overflow. It is exact up to 2^53 tokens and converts back to `u64`
            // with saturation, so one absurd row cannot stop cost tracking.
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT provider_id, model_id, COUNT(*),
                        TOTAL(input_tokens), TOTAL(output_tokens), TOTAL(reasoning_tokens),
                        TOTAL(cached_tokens), TOTAL(cache_creation_tokens), SUM(cost_usd),
                        {price_period} AS price_period
                 FROM usage_ledger
                 WHERE occurred_at >= ?1
                 GROUP BY provider_id, model_id, cost_usd IS NULL, price_period",
            ))?;
            let mut rows = stmt.query(params![since.map_or(i64::MIN, to_micros)])?;
            while let Some(row) = rows.next()? {
                let provider: String = row.get(0)?;
                let model: String = row.get(1)?;
                let Ok(kind) = enum_from_string::<ProviderKind>("ledger provider", &provider)
                else {
                    continue;
                };
                // Float casts saturate and turn negative totals into 0.
                let tokens = |index: usize| -> rusqlite::Result<u64> {
                    Ok(row.get::<_, f64>(index)? as u64)
                };
                let requests = u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0);
                let usage = TokenUsage {
                    input_tokens: tokens(3)?,
                    output_tokens: tokens(4)?,
                    reasoning_tokens: tokens(5)?,
                    cached_tokens: tokens(6)?,
                    cache_creation_tokens: tokens(7)?,
                };
                // Any instant in the group's price period selects the same rates.
                let period = usize::try_from(row.get::<_, i64>(9)?).unwrap_or(0);
                let priced_at = period
                    .checked_sub(1)
                    .and_then(|index| price_changes.get(index).copied())
                    .unwrap_or(DateTime::<Utc>::MIN_UTC);
                let cost = row
                    .get::<_, Option<f64>>(8)?
                    .or_else(|| estimate_cost_for_model_at(kind, &model, &usage, priced_at));
                record_cost_group(&mut acc, kind, model, requests, usage, cost);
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

/// SQL expression numbering the price period of a ledger entry: 0 before the first price
/// change, 1 from the first change on, and so forth. Only integers are interpolated.
fn price_period_sql(price_changes: &[DateTime<Utc>]) -> String {
    if price_changes.is_empty() {
        return "0".to_owned();
    }
    price_changes
        .iter()
        .map(|&change| format!("(occurred_at >= {})", to_micros(change)))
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
