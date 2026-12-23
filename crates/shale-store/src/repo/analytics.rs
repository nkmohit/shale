//! Token usage and cost summary analytics across messages and arena runs.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Row, params};
use shale_core::{
    ArenaColumn, CostPeriod, CostSummary, ModelCostBreakdown, ModelPricing, ProviderKind,
    TokenUsage, estimate_cost_for_model_at, pricing_change_instants, pricing_for_model_at,
    turn_request_count,
};

use crate::db::Store;
use crate::error::StoreResult;

use super::{enum_from_string, to_micros};

/// Analytics.
impl Store {
    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from the usage recorded on stored messages and arena session columns.
    ///
    /// Messages are priced one by one like [`shale_core::Message::estimated_cost_usd`], at
    /// the rates in effect when they were created. Arena columns use their recorded
    /// `cost_usd` when finite and non-negative, falling back to
    /// [`shale_core::estimate_cost_for_model_at`] at session creation. Models without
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
        self.with_read_snapshot(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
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
                        record_request_cost(acc, col.provider_kind, col.model_id, usage, cost);
                    }
                    Ok(())
                };

            let cutoff_micros = since.map_or(i64::MIN, to_micros);
            // Prompt-length tiers are decided per request, so messages must be priced
            // one by one: summing tokens in SQL first would lose which rates apply.
            let mut pricer = MessagePricer::default();
            let mut msg_stmt = conn.prepare_cached(&format!(
                "SELECT {MESSAGE_USAGE_COLUMNS}
                 FROM messages
                 WHERE usage_input_tokens IS NOT NULL
                   AND provider_id IS NOT NULL
                   AND model_id IS NOT NULL
                   AND created_at >= ?1"
            ))?;
            let mut msg_rows = msg_stmt.query(params![cutoff_micros])?;
            while let Some(row) = msg_rows.next()? {
                if let Some((kind, model, usage, cost)) = pricer.price_row(conn, row)? {
                    record_request_cost(&mut acc, kind, model, usage, cost);
                }
            }

            let mut arena_stmt = conn.prepare_cached(
                "SELECT columns_json, created_at FROM arena_sessions WHERE created_at >= ?1",
            )?;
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

/// Columns read by [`MessagePricer::price_row`], in order. Rows must have a non-null
/// `usage_input_tokens`, `provider_id`, and `model_id`.
pub(super) const MESSAGE_USAGE_COLUMNS: &str = "provider_id, model_id, usage_input_tokens, \
     COALESCE(usage_output_tokens, 0), COALESCE(usage_reasoning_tokens, 0), \
     COALESCE(usage_cached_tokens, 0), COALESCE(usage_cache_creation_tokens, 0), \
     status = 'complete', seq, created_at";

/// Provider, model, usage, and USD cost of one stored message. The cost is `None` when
/// the model has no known price.
type PricedUsage = (ProviderKind, String, TokenUsage, Option<f64>);

/// Prices stored messages one at a time, with the same result as
/// [`shale_core::Message::estimated_cost_usd`] but without loading their content.
pub(super) struct MessagePricer {
    /// Instants at which built-in prices change, ascending.
    price_changes: Vec<DateTime<Utc>>,
    /// Price lookups scan a table, so each provider/model pair is resolved once per
    /// price period. The period is the number of `price_changes` already in effect.
    pricing: HashMap<(ProviderKind, String, usize), Option<ModelPricing>>,
}

impl Default for MessagePricer {
    fn default() -> Self {
        Self {
            price_changes: pricing_change_instants(),
            pricing: HashMap::new(),
        }
    }
}

impl MessagePricer {
    /// Reads a [`MESSAGE_USAGE_COLUMNS`] row and prices it. Returns `None` for rows from
    /// a provider this build does not know.
    pub(super) fn price_row(
        &mut self,
        conn: &Connection,
        row: &Row<'_>,
    ) -> StoreResult<Option<PricedUsage>> {
        let provider: String = row.get(0)?;
        let Ok(kind) = enum_from_string::<ProviderKind>("message provider", &provider) else {
            return Ok(None);
        };
        let tokens = |index: usize| -> rusqlite::Result<u64> {
            Ok(u64::try_from(row.get::<_, i64>(index)?).unwrap_or(0))
        };
        let usage = TokenUsage {
            input_tokens: tokens(2)?,
            output_tokens: tokens(3)?,
            reasoning_tokens: tokens(4)?,
            cached_tokens: tokens(5)?,
            cache_creation_tokens: tokens(6)?,
        };
        let created_at =
            DateTime::from_timestamp_micros(row.get(9)?).unwrap_or(DateTime::<Utc>::MIN_UTC);
        let period = self
            .price_changes
            .partition_point(|change| *change <= created_at);
        let key = (kind, row.get::<_, String>(1)?, period);
        let pricing = match self.pricing.get(&key) {
            Some(known) => *known,
            None => {
                let looked_up = pricing_for_model_at(kind, &key.1, created_at);
                self.pricing.insert(key.clone(), looked_up);
                looked_up
            }
        };
        let cost = match pricing {
            Some(pricing) => {
                // How many requests the usage covers only matters when the total passes the
                // threshold, so the potentially large tool-call JSON is rarely parsed.
                let may_be_long = pricing
                    .long_context
                    .is_some_and(|tier| usage.input_tokens > tier.above_prompt_tokens);
                let requests = if may_be_long {
                    turn_request_count(last_tool_round(conn, row.get(8)?)?, row.get(7)?)
                } else {
                    1
                };
                Some(pricing.estimate_turn_cost_usd(&usage, requests))
            }
            None => None,
        };
        Ok(Some((kind, key.1, usage, cost)))
    }
}

/// Returns the highest tool round on the message with the given `seq`, or `None` if it
/// made no tool calls.
fn last_tool_round(conn: &Connection, seq: i64) -> StoreResult<Option<u32>> {
    let round: Option<i64> = conn
        .prepare_cached(
            "SELECT MAX(COALESCE(json_extract(call.value, '$.round_index'), 0))
             FROM messages m,
                  json_each(CASE WHEN json_valid(m.tool_calls_json)
                                 THEN m.tool_calls_json ELSE '[]' END) call
             WHERE m.seq = ?1",
        )?
        .query_row(params![seq], |r| r.get(0))?;
    Ok(round.map(|value| u32::try_from(value).unwrap_or(0)))
}

fn record_request_cost(
    acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
    kind: ProviderKind,
    model: String,
    usage: TokenUsage,
    cost: Option<f64>,
) {
    let entry = acc.entry((kind, model)).or_default();
    entry.0 = entry.0.saturating_add(1);
    match cost {
        Some(usd) => entry.3 += usd,
        None => entry.1 = entry.1.saturating_add(1),
    }
    entry.2 += usage;
}
