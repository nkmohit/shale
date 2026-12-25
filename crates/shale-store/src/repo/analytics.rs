//! Token usage and cost summary analytics over the usage ledger.

use std::collections::HashMap;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, params, params_from_iter};
use shale_core::usage_by_day::{DailyUsageRow, UsageTotals, utc_offsets_between};
use shale_core::{
    CostPeriod, CostSummary, ModelCostBreakdown, ModelPricing, ProviderKind, ReplyPricing,
    TokenUsage, estimate_cost_with_images_at, pricing_change_instants, pricing_for_model_at,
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
    /// Entries with a recorded `cost_usd` use it, and those with a stored
    /// [`shale_core::ReplyPricing`] that; the rest are priced one by one with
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
        self.with_read_conn(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            for_each_cost_group(
                conn,
                &[since],
                now,
                |_| 0,
                |group| {
                    record_cost_group(
                        &mut acc,
                        group.provider_kind,
                        group.model_id.to_owned(),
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
        let [rows] = self.daily_usage_of([since], offset_at)?;
        Ok(rows)
    }

    /// [`Store::daily_usage`] for several start times at once, read in one pass over the ledger.
    pub fn daily_usage_of<const N: usize>(
        &self,
        starts: [Option<DateTime<Utc>>; N],
        offset_at: impl Fn(DateTime<Utc>) -> FixedOffset,
    ) -> StoreResult<[Vec<DailyUsageRow>; N]> {
        self.with_read_conn(|conn| {
            // Two subqueries, because SQLite uses the index only for a lone MIN or MAX.
            let (first, last): (Option<i64>, Option<i64>) = conn
                .prepare_cached(
                    "SELECT (SELECT MIN(occurred_at) FROM usage_ledger WHERE occurred_at >= ?1),
                            (SELECT MAX(occurred_at) FROM usage_ledger)",
                )?
                .query_row(
                    params![earliest_micros(&starts).unwrap_or(i64::MIN)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
            let (Some(first), Some(last)) = (first, last) else {
                return Ok(std::array::from_fn(|_| Vec::new()));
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

            let mut results: [Vec<DailyUsageRow>; N] = std::array::from_fn(|_| Vec::new());
            for_each_cost_group(conn, &starts, Utc::now(), local_day, |group| {
                let date = date_of_unix_day(group.day);
                let totals =
                    UsageTotals::of_requests(group.request_count, group.usage, group.cost_usd);
                for (start, rows) in starts.iter().zip(&mut results) {
                    if start.is_some_and(|start| group.from_micros < Some(to_micros(start))) {
                        continue;
                    }
                    // Groups of one day, provider, and model follow each other.
                    match rows.last_mut() {
                        Some(row)
                            if row.date == date
                                && row.provider_kind == group.provider_kind
                                && row.model_id == group.model_id =>
                        {
                            row.totals.add(&totals);
                        }
                        _ => rows.push(DailyUsageRow {
                            date,
                            provider_kind: group.provider_kind,
                            model_id: group.model_id.to_owned(),
                            totals,
                        }),
                    }
                }
            })?;
            Ok(results)
        })
    }
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Earliest of `starts`, or `None` if one of them covers all time.
fn earliest_micros(starts: &[Option<DateTime<Utc>>]) -> Option<i64> {
    // `None` sorts before every time.
    starts.iter().copied().min().flatten().map(to_micros)
}

/// Ledger entries that share a day, a provider, a model, and one set of rates.
struct CostGroup<'a> {
    /// Result of the `day_of` function given to [`for_each_cost_group`].
    day: i64,
    /// The latest start time or price change at or before all entries of the group.
    from_micros: Option<i64>,
    provider_kind: ProviderKind,
    model_id: &'a str,
    request_count: u64,
    usage: TokenUsage,
    /// Recorded or estimated cost, or `None` if the model has no known price.
    cost_usd: Option<f64>,
}

/// Groups the ledger entries at or after the earliest of `starts` and prices each group. Every
/// figure of spend comes from here, so totals, days, and the budget cannot use different rules.
/// No group has entries on both sides of one of the `starts`.
///
/// Price changes after `now` are ignored, so usage dated in the future gets today's rates.
///
/// `day_of` numbers the day of an entry from its time in microseconds. Groups are sorted by
/// day, provider, and model.
///
/// The entries are added up here and not with `GROUP BY`, because SQLite sorts all of them to
/// group them, which takes most of the time of the query. The loop runs once per entry, so it
/// avoids allocations and does not hash more than the model name.
fn for_each_cost_group(
    conn: &Connection,
    starts: &[Option<DateTime<Utc>>],
    now: DateTime<Utc>,
    day_of: impl Fn(i64) -> i64,
    mut handle_group: impl FnMut(CostGroup<'_>),
) -> StoreResult<()> {
    /// Entries with and without a known cost are kept apart to count the latter.
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct GroupKey {
        day: i64,
        /// Index into `models`.
        model: usize,
        /// Number of `boundaries` at or before the entry.
        segment: usize,
        has_cost: bool,
    }

    struct LedgerProvider {
        name: Vec<u8>,
        /// `None` if this version does not know the provider. Its entries are left out.
        kind: Option<ProviderKind>,
        /// Index into `models` by model name.
        models: HashMap<Vec<u8>, usize>,
    }

    // Times that no group may span: price changes and starts.
    let mut boundaries: Vec<i64> = pricing_change_instants()
        .into_iter()
        .filter(|&change| change <= now)
        .chain(starts.iter().copied().flatten())
        .map(to_micros)
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut providers: Vec<LedgerProvider> = Vec::new();
    let mut models: Vec<(ProviderKind, String)> = Vec::new();
    let mut groups: Vec<(GroupKey, (u64, TokenUsage, f64))> = Vec::new();
    let mut group_index: HashMap<GroupKey, usize> = HashMap::new();
    // Last group of each model, without and with a known cost. Neighbouring entries mostly
    // share a day, so this replaces nearly all lookups in `group_index`.
    let mut last_groups: Vec<[Option<usize>; 2]> = Vec::new();

    // Without a condition SQLite reads the table from start to end. With one it uses the index
    // on `occurred_at` and looks up each entry in the table, which is slower per entry.
    let earliest = earliest_micros(starts);
    let mut stmt = conn.prepare_cached(if earliest.is_some() {
        "SELECT provider_id, model_id, occurred_at, input_tokens, output_tokens,
                reasoning_tokens, cached_tokens, cache_creation_tokens, cost_usd,
                request_count, generated_images, pricing_json
         FROM usage_ledger
         WHERE occurred_at >= ?1"
    } else {
        "SELECT provider_id, model_id, occurred_at, input_tokens, output_tokens,
                reasoning_tokens, cached_tokens, cache_creation_tokens, cost_usd,
                request_count, generated_images, pricing_json
         FROM usage_ledger"
    })?;
    // Finding the rates of a model searches the whole price table, so it is done only once.
    let mut rates: HashMap<(usize, usize), Option<ModelPricing>> = HashMap::new();
    let mut rows = stmt.query(params_from_iter(earliest))?;
    while let Some(row) = rows.next()? {
        let provider_name = row.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?;
        // There are only a few providers, so comparing them is faster than hashing.
        let position = providers.iter().position(|p| p.name == provider_name);
        let provider = match position {
            Some(position) => &mut providers[position],
            None => {
                let name = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
                providers.push(LedgerProvider {
                    name: provider_name.to_owned(),
                    kind: enum_from_string("ledger provider", name).ok(),
                    models: HashMap::new(),
                });
                let last = providers.len() - 1;
                &mut providers[last]
            }
        };
        let Some(kind) = provider.kind else {
            continue;
        };
        let model_name = row.get_ref(1)?.as_bytes().map_err(rusqlite::Error::from)?;
        let model = match provider.models.get(model_name) {
            Some(&index) => index,
            None => {
                let name = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
                models.push((kind, name.to_owned()));
                last_groups.push([None; 2]);
                provider
                    .models
                    .insert(model_name.to_owned(), models.len() - 1);
                models.len() - 1
            }
        };

        let occurred_at: i64 = row.get(2)?;
        let entry_usage = TokenUsage {
            input_tokens: token_count(row, 3)?,
            output_tokens: token_count(row, 4)?,
            reasoning_tokens: token_count(row, 5)?,
            cached_tokens: token_count(row, 6)?,
            cache_creation_tokens: token_count(row, 7)?,
            provider_cost_usd: None,
        };
        let turn_requests = token_count(row, 9)?;
        let segment = boundaries.partition_point(|&boundary| boundary <= occurred_at);
        // Prompt-length tiers are decided per request, so entries are priced one by one: adding
        // up their tokens first would lose which rates apply.
        let images = token_count(row, 10)?;
        // Any instant in the segment selects the same rates.
        let priced_at = segment
            .checked_sub(1)
            .and_then(|index| DateTime::from_timestamp_micros(boundaries[index]))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let pricing = stored_pricing(row.get(11)?);
        let cost = row
            .get::<_, Option<f64>>(8)?
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
            .or_else(|| {
                if let Some(pricing) = pricing {
                    return pricing.cost_usd(&entry_usage, turn_requests);
                }
                if images > 0 {
                    let model_id = &models[model].1;
                    return estimate_cost_with_images_at(
                        kind,
                        model_id,
                        &entry_usage,
                        images,
                        priced_at,
                    );
                }
                rates
                    .entry((model, segment))
                    .or_insert_with(|| pricing_for_model_at(kind, &models[model].1, priced_at))
                    .map(|pricing| pricing.estimate_turn_cost_usd(&entry_usage, turn_requests))
            });
        let key = GroupKey {
            day: day_of(occurred_at),
            model,
            segment,
            has_cost: cost.is_some(),
        };
        let last_group = &mut last_groups[model][usize::from(key.has_cost)];
        let index = match *last_group {
            Some(index) if groups[index].0 == key => index,
            _ => *group_index.entry(key).or_insert_with(|| {
                groups.push((key, Default::default()));
                groups.len() - 1
            }),
        };
        *last_group = Some(index);
        let (requests, usage, cost_sum) = &mut groups[index].1;
        // Sums saturate, so one absurd row cannot stop cost tracking.
        *requests = requests.saturating_add(1);
        *usage += entry_usage;
        *cost_sum += cost.unwrap_or(0.0);
    }

    // Numbers the models by provider and name, so that sorting the groups compares no text. The
    // fixed order also keeps the rounding of later sums the same from run to run.
    let mut order: Vec<usize> = (0..models.len()).collect();
    order.sort_by(|&a, &b| models[a].cmp(&models[b]));
    let mut ranks = vec![0; models.len()];
    for (rank, &model) in order.iter().enumerate() {
        ranks[model] = rank;
    }
    groups.sort_unstable_by_key(|(key, _)| (key.day, ranks[key.model], key.segment, key.has_cost));

    for (key, (request_count, usage, cost_sum)) in groups {
        let (provider_kind, model_id) = &models[key.model];
        let from_micros = key.segment.checked_sub(1).map(|index| boundaries[index]);
        let cost_usd = key.has_cost.then_some(cost_sum);
        handle_group(CostGroup {
            day: key.day,
            from_micros,
            provider_kind: *provider_kind,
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

/// Reads the price stored with a message. One that cannot be read counts as unknown, because
/// the price of the model name would be a guess.
pub(super) fn stored_pricing(json: Option<String>) -> Option<ReplyPricing> {
    json.map(|json| serde_json::from_str(&json).unwrap_or(ReplyPricing::Unknown))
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
