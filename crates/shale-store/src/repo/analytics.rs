//! Token usage and cost summary analytics over the usage ledger.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::params;
use shale_core::{
    CostPeriod, CostSummary, ModelCostBreakdown, ModelPricing, ProviderKind, TokenUsage,
    pricing_change_instants, pricing_for_model_at,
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
    /// Entries with a recorded `cost_usd` use it; the rest are priced one by one with
    /// [`shale_core::pricing_for_model_at`] at the rates in effect when they occurred, or at
    /// today's rates if they are dated in the future (see
    /// [`shale_core::Message::estimated_cost_usd`]). Models without known pricing contribute
    /// tokens and increment `unpriced_requests` instead of silently counting as `$0.00`.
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
        self.compute_cost_summary_as_of(period.since(now), now)
    }

    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from ledger entries at or after `since` (or all time when `since` is
    /// `None`).
    pub fn compute_cost_summary_since(
        &self,
        since: Option<DateTime<Utc>>,
    ) -> StoreResult<CostSummary> {
        self.compute_cost_summary_as_of(since, Utc::now())
    }

    fn compute_cost_summary_as_of(
        &self,
        since: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> StoreResult<CostSummary> {
        // Without the changes still to come, usage dated in the future gets today's rates.
        let mut price_changes = pricing_change_instants();
        price_changes.retain(|&change| change <= now);
        self.with_read_conn(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            // Price lookups scan a table, so each provider/model pair is resolved once per
            // price period. The period is the number of `price_changes` already in effect.
            let mut prices: HashMap<(ProviderKind, String, usize), Option<ModelPricing>> =
                HashMap::new();
            // Prompt-length tiers are decided per request, so rows without a recorded cost
            // must be priced one by one: summing tokens in SQL first would lose which rates
            // apply.
            let mut stmt = conn.prepare_cached(
                "SELECT provider_id, model_id, input_tokens, output_tokens, reasoning_tokens,
                        cached_tokens, cache_creation_tokens, request_count, occurred_at,
                        cost_usd
                 FROM usage_ledger
                 WHERE occurred_at >= ?1",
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
                let usage = TokenUsage {
                    input_tokens: count(2)?,
                    output_tokens: count(3)?,
                    reasoning_tokens: count(4)?,
                    cached_tokens: count(5)?,
                    cache_creation_tokens: count(6)?,
                };
                let requests = count(7)?;
                let at = DateTime::from_timestamp_micros(row.get(8)?)
                    .unwrap_or(DateTime::<Utc>::MIN_UTC)
                    .min(now);
                let cost = row.get::<_, Option<f64>>(9)?.or_else(|| {
                    let period = price_changes.partition_point(|change| *change <= at);
                    prices
                        .entry((kind, model.clone(), period))
                        .or_insert_with(|| pricing_for_model_at(kind, &model, at))
                        .map(|pricing| pricing.estimate_turn_cost_usd(&usage, requests))
                });
                record_cost_group(&mut acc, kind, model, 1, usage, cost);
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
