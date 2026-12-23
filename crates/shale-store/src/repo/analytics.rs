//! Token usage and cost summary analytics over the usage ledger.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::params;
use shale_core::{
    CostPeriod, CostSummary, ModelCostBreakdown, ProviderKind, TokenUsage, estimate_cost_for_model,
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
    /// [`shale_core::estimate_cost_for_model`]. Models without known pricing
    /// contribute tokens and increment `unpriced_requests` instead of silently
    /// counting as `$0.00`.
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
        self.with_read_conn(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            // Rows with and without a recorded cost are grouped separately
            // because only the latter are priced from their token counts.
            let mut stmt = conn.prepare_cached(
                "SELECT provider_id, model_id, COUNT(*),
                        SUM(input_tokens), SUM(output_tokens), SUM(reasoning_tokens),
                        SUM(cached_tokens), SUM(cache_creation_tokens), SUM(cost_usd)
                 FROM usage_ledger
                 WHERE occurred_at >= ?1
                 GROUP BY provider_id, model_id, cost_usd IS NULL",
            )?;
            let mut rows = stmt.query(params![since.map_or(i64::MIN, to_micros)])?;
            while let Some(row) = rows.next()? {
                let provider: String = row.get(0)?;
                let model: String = row.get(1)?;
                let Ok(kind) = enum_from_string::<ProviderKind>("ledger provider", &provider)
                else {
                    continue;
                };
                let count = |index: usize| -> rusqlite::Result<u64> {
                    Ok(u64::try_from(row.get::<_, i64>(index)?).unwrap_or(0))
                };
                let requests = count(2)?;
                let usage = TokenUsage {
                    input_tokens: count(3)?,
                    output_tokens: count(4)?,
                    reasoning_tokens: count(5)?,
                    cached_tokens: count(6)?,
                    cache_creation_tokens: count(7)?,
                };
                let cost = row
                    .get::<_, Option<f64>>(8)?
                    .or_else(|| estimate_cost_for_model(kind, &model, &usage));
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
