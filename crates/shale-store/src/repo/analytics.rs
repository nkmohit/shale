//! Token usage and cost summary analytics over the usage ledger.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, params};
use shale_core::usage_by_day::{DailyUsageRow, UsageTotals, utc_offsets_between};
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
        self.with_read_conn(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            for_each_cost_group(
                conn,
                since,
                |_| 0,
                |group| {
                    record_cost_group(
                        &mut acc,
                        group.provider_kind,
                        group.model_id,
                        group.request_count,
                        group.usage,
                        group.cost_usd,
                    );
                },
            )?;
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

    /// Aggregates usage per local calendar day, provider, and model from ledger entries at or
    /// after `since` (or all time when `since` is `None`), oldest day first.
    ///
    /// `offset_at` gives the UTC offset of the user's time zone at an instant, so days stay
    /// right across daylight saving changes. Prices follow the same rules as
    /// [`Store::compute_cost_summary_since`], which adds up the same groups.
    pub fn daily_usage(
        &self,
        since: Option<DateTime<Utc>>,
        offset_at: impl Fn(DateTime<Utc>) -> FixedOffset,
    ) -> StoreResult<Vec<DailyUsageRow>> {
        self.with_read_conn(|conn| {
            // Two subqueries, because SQLite uses the index only for a lone MIN or MAX.
            let (first, last): (Option<i64>, Option<i64>) = conn
                .prepare_cached(
                    "SELECT (SELECT MIN(occurred_at) FROM usage_ledger WHERE occurred_at >= ?1),
                            (SELECT MAX(occurred_at) FROM usage_ledger)",
                )?
                .query_row(params![since.map_or(i64::MIN, to_micros)], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            let (Some(first), Some(last)) = (first, last) else {
                return Ok(Vec::new());
            };
            let instant = |micros: i64| {
                let limit = if micros < 0 {
                    DateTime::<Utc>::MIN_UTC
                } else {
                    DateTime::<Utc>::MAX_UTC
                };
                DateTime::from_timestamp_micros(micros).unwrap_or(limit)
            };
            let offsets: Vec<(i64, i64)> =
                utc_offsets_between(instant(first), instant(last), offset_at)
                    .into_iter()
                    .map(|(from, offset)| {
                        (
                            to_micros(from),
                            i64::from(offset.local_minus_utc()) * 1_000_000,
                        )
                    })
                    .collect();
            let local_day = |occurred_at: i64| {
                // The first offset also covers entries before its own start.
                let index = offsets.partition_point(|&(from, _)| from <= occurred_at);
                let offset = offsets.get(index.saturating_sub(1)).map_or(0, |o| o.1);
                occurred_at
                    .saturating_add(offset)
                    .div_euclid(MICROS_PER_DAY)
            };

            let mut days: BTreeMap<(i64, ProviderKind, String), UsageTotals> = BTreeMap::new();
            for_each_cost_group(conn, since, local_day, |group| {
                days.entry((group.day, group.provider_kind, group.model_id))
                    .or_default()
                    .add(&UsageTotals::of_requests(
                        group.request_count,
                        group.usage,
                        group.cost_usd,
                    ));
            })?;
            Ok(days
                .into_iter()
                .map(|((day, provider_kind, model_id), totals)| DailyUsageRow {
                    date: date_of_unix_day(day),
                    provider_kind,
                    model_id,
                    totals,
                })
                .collect())
        })
    }
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Ledger entries that share a day, a provider, a model, and one set of rates.
struct CostGroup {
    /// Result of the `day_of` function given to [`for_each_cost_group`].
    day: i64,
    provider_kind: ProviderKind,
    model_id: String,
    request_count: u64,
    usage: TokenUsage,
    /// Recorded or estimated cost, or `None` if the model has no known price.
    cost_usd: Option<f64>,
}

/// Groups the ledger entries at or after `since` and prices each group. Every figure of spend
/// comes from here, so totals, days, and the budget cannot use different rules.
///
/// `day_of` numbers the day of an entry from its time in microseconds.
///
/// The entries are added up here and not with `GROUP BY`, because SQLite sorts all of them to
/// group them, which takes most of the time of the query.
fn for_each_cost_group(
    conn: &Connection,
    since: Option<DateTime<Utc>>,
    day_of: impl Fn(i64) -> i64,
    mut handle_group: impl FnMut(CostGroup),
) -> StoreResult<()> {
    /// Entries with and without a recorded cost are kept apart because only the latter are
    /// priced from their token counts, and each price period because its rates differ.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct GroupKey {
        day: i64,
        /// Index into `models`.
        model: usize,
        /// Number of price changes that happened before the entry.
        price_period: usize,
        has_cost: bool,
    }

    let price_changes = pricing_change_instants();
    let price_change_micros: Vec<i64> = price_changes.iter().copied().map(to_micros).collect();

    let mut models: Vec<(ProviderKind, String)> = Vec::new();
    let mut model_index: HashMap<String, (ProviderKind, HashMap<String, usize>)> = HashMap::new();
    let mut groups: HashMap<GroupKey, (u64, TokenUsage, f64)> = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT provider_id, model_id, occurred_at, input_tokens, output_tokens,
                reasoning_tokens, cached_tokens, cache_creation_tokens, cost_usd
         FROM usage_ledger
         WHERE occurred_at >= ?1",
    )?;
    let mut rows = stmt.query(params![since.map_or(i64::MIN, to_micros)])?;
    while let Some(row) = rows.next()? {
        let provider = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
        let model = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
        if !model_index.contains_key(provider) {
            let Ok(kind) = enum_from_string::<ProviderKind>("ledger provider", provider) else {
                continue;
            };
            model_index.insert(provider.to_owned(), (kind, HashMap::new()));
        }
        let Some((kind, provider_models)) = model_index.get_mut(provider) else {
            continue;
        };
        let model = match provider_models.get(model) {
            Some(&index) => index,
            None => {
                models.push((*kind, model.to_owned()));
                provider_models.insert(model.to_owned(), models.len() - 1);
                models.len() - 1
            }
        };

        let occurred_at: i64 = row.get(2)?;
        let cost: Option<f64> = row.get(8)?;
        let key = GroupKey {
            day: day_of(occurred_at),
            model,
            price_period: price_change_micros.partition_point(|&change| change <= occurred_at),
            has_cost: cost.is_some(),
        };
        let (requests, usage, cost_sum) = groups.entry(key).or_default();
        // Sums saturate, so one absurd row cannot stop cost tracking.
        *requests = requests.saturating_add(1);
        *usage += TokenUsage {
            input_tokens: token_count(row, 3)?,
            output_tokens: token_count(row, 4)?,
            reasoning_tokens: token_count(row, 5)?,
            cached_tokens: token_count(row, 6)?,
            cache_creation_tokens: token_count(row, 7)?,
        };
        *cost_sum += cost.unwrap_or(0.0);
    }

    // A fixed order keeps the rounding of later sums the same from run to run.
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|(key, _)| *key);
    for (key, (request_count, usage, cost_sum)) in groups {
        let (provider_kind, model_id) = models[key.model].clone();
        let cost_usd = if key.has_cost {
            Some(cost_sum)
        } else {
            // Any instant in the group's price period selects the same rates.
            let priced_at = key
                .price_period
                .checked_sub(1)
                .and_then(|index| price_changes.get(index).copied())
                .unwrap_or(DateTime::<Utc>::MIN_UTC);
            estimate_cost_for_model_at(provider_kind, &model_id, &usage, priced_at)
        };
        handle_group(CostGroup {
            day: key.day,
            provider_kind,
            model_id,
            request_count,
            usage,
            cost_usd,
        });
    }
    Ok(())
}

/// Reads a token count. SQLite keeps a number too large for an integer as a float, and the
/// conversion saturates. Negative counts become 0.
fn token_count(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(count) => u64::try_from(count).unwrap_or(0),
        ValueRef::Real(count) => count as u64,
        _ => 0,
    })
}

/// Calendar date `day` days after 1970-01-01. A date out of range becomes the nearest one, so a
/// damaged time never hides the spend.
fn date_of_unix_day(day: i64) -> NaiveDate {
    let limit = if day < 0 {
        NaiveDate::MIN
    } else {
        NaiveDate::MAX
    };
    Duration::try_days(day)
        .and_then(|days| NaiveDate::default().checked_add_signed(days))
        .unwrap_or(limit)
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
