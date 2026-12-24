//! Usage and spend per calendar day and provider, with chart buckets and a CSV form.
//!
//! Days are calendar days in the user's time zone. The store groups the usage ledger into
//! [`DailyUsageRow`]s, and everything here works on those few rows, never on single requests.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Days, Duration, FixedOffset, Months, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::analytics::{CostPeriod, CostSummary, ModelCostBreakdown};
use crate::provider::{ProviderKind, TokenUsage};

/// How much of an amount of spend is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostKnowledge {
    /// Every request has a price, or there were no requests.
    Known,
    /// Some requests have no known price, so the real cost is at least the amount shown.
    AtLeast,
    /// No request has a known price.
    Unknown,
}

impl CostKnowledge {
    #[must_use]
    pub const fn of(request_count: u64, unpriced_requests: u64) -> Self {
        if unpriced_requests == 0 {
            Self::Known
        } else if unpriced_requests >= request_count {
            Self::Unknown
        } else {
            Self::AtLeast
        }
    }
}

/// Requests, tokens, and known cost of a group of ledger entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub request_count: u64,
    /// Requests without a known price. They are not part of `cost_usd`.
    pub unpriced_requests: u64,
    pub usage: TokenUsage,
    pub cost_usd: f64,
}

impl UsageTotals {
    /// Totals of `request_count` requests that share one cost, `None` if it is unknown.
    #[must_use]
    pub fn of_requests(request_count: u64, usage: TokenUsage, cost_usd: Option<f64>) -> Self {
        Self {
            request_count,
            unpriced_requests: if cost_usd.is_none() { request_count } else { 0 },
            usage,
            cost_usd: cost_usd.unwrap_or(0.0),
        }
    }

    pub fn add(&mut self, other: &Self) {
        self.request_count = self.request_count.saturating_add(other.request_count);
        self.unpriced_requests = self
            .unpriced_requests
            .saturating_add(other.unpriced_requests);
        self.usage += other.usage;
        self.cost_usd += other.cost_usd;
    }

    #[must_use]
    pub const fn cost_knowledge(&self) -> CostKnowledge {
        CostKnowledge::of(self.request_count, self.unpriced_requests)
    }
}

/// Usage of one model on one local calendar day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyUsageRow {
    pub date: NaiveDate,
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub totals: UsageTotals,
}

/// Usage of one provider on one local calendar day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyProviderUsage {
    pub date: NaiveDate,
    pub provider_kind: ProviderKind,
    pub totals: UsageTotals,
}

/// Usage per day and provider over a range of local calendar days.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageByDay {
    first_day: NaiveDate,
    /// End of the range. Entries can be dated later if the computer's clock was ahead.
    today: NaiveDate,
    /// Sorted by day, then provider. Days without usage have no entry.
    entries: Vec<DailyProviderUsage>,
}

impl UsageByDay {
    /// Folds `rows` into days and providers. The range runs from `range_start`, or the first
    /// day with usage if `None`, to `today`, and starts earlier if a row lies before it.
    #[must_use]
    pub fn from_rows(
        rows: &[DailyUsageRow],
        range_start: Option<NaiveDate>,
        today: NaiveDate,
    ) -> Self {
        let first_used = rows.iter().map(|row| row.date).min();
        let mut by_day = Self {
            first_day: range_start.or(first_used).unwrap_or(today).min(today),
            today,
            entries: Vec::new(),
        };
        for row in rows {
            by_day.add(row.date, row.provider_kind, &row.totals);
        }
        by_day
    }

    /// Ends the range at `today`. The date can also move back, when a wrong clock is corrected.
    pub fn set_today(&mut self, today: NaiveDate) {
        self.today = today;
        self.first_day = self.first_day.min(today);
    }

    /// Adds usage to a day. The range starts earlier if the day lies before it, but a day
    /// after today never makes it longer.
    pub fn add(&mut self, date: NaiveDate, provider_kind: ProviderKind, totals: &UsageTotals) {
        self.first_day = self.first_day.min(date);
        match self
            .entries
            .binary_search_by_key(&(date, provider_kind), |e| (e.date, e.provider_kind))
        {
            Ok(index) => self.entries[index].totals.add(totals),
            Err(index) => self.entries.insert(
                index,
                DailyProviderUsage {
                    date,
                    provider_kind,
                    totals: *totals,
                },
            ),
        }
    }

    #[must_use]
    pub const fn first_day(&self) -> NaiveDate {
        self.first_day
    }

    #[must_use]
    pub const fn today(&self) -> NaiveDate {
        self.today
    }

    #[must_use]
    pub fn entries(&self) -> &[DailyProviderUsage] {
        &self.entries
    }

    /// Splits the range into the bars of a chart, oldest first. Steps without usage are
    /// included, so the time axis is even. All usage dated after today shares one last bar,
    /// so one wrong date cannot change the axis and the bars still add up to the total.
    #[must_use]
    pub fn chart(&self) -> UsageChart {
        /// Longest range whose empty steps are filled in. Only a badly wrong clock can produce
        /// a longer one, and filling it could take hundreds of thousands of bars.
        const MAX_FILLED_YEARS: i64 = 100;

        let days = self.today.signed_duration_since(self.first_day).num_days();
        let step = ChartStep::for_range(days);
        let mut buckets: BTreeMap<NaiveDate, UsageBucket> = BTreeMap::new();
        if days <= MAX_FILLED_YEARS * 366 {
            let mut start = Some(step.start_of(self.first_day));
            while let Some(date) = start.filter(|date| *date <= self.today) {
                buckets.insert(date, UsageBucket::empty(date));
                start = step.next(date);
            }
        }
        let mut later: Option<UsageBucket> = None;
        for entry in &self.entries {
            let bucket = if entry.date > self.today {
                later.get_or_insert_with(|| UsageBucket {
                    later_than_today: true,
                    ..UsageBucket::empty(entry.date)
                })
            } else {
                let start = step.start_of(entry.date);
                buckets
                    .entry(start)
                    .or_insert_with(|| UsageBucket::empty(start))
            };
            bucket.totals.add(&entry.totals);
            match bucket
                .by_provider
                .iter_mut()
                .find(|(kind, _)| *kind == entry.provider_kind)
            {
                Some((_, totals)) => totals.add(&entry.totals),
                None => bucket.by_provider.push((entry.provider_kind, entry.totals)),
            }
        }
        UsageChart {
            step,
            buckets: buckets.into_values().chain(later).collect(),
        }
    }
}

/// Length of time that one chart bar covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartStep {
    Day,
    /// Weeks start on Monday.
    Week,
    Month,
    Year,
}

impl ChartStep {
    /// Shortest step that keeps the number of bars readable.
    const fn for_range(days: i64) -> Self {
        match days {
            ..=92 => Self::Day,
            93..=730 => Self::Week,
            731..=3660 => Self::Month,
            _ => Self::Year,
        }
    }

    fn start_of(self, date: NaiveDate) -> NaiveDate {
        match self {
            Self::Day => Some(date),
            Self::Week => {
                let since_monday = u64::from(date.weekday().num_days_from_monday());
                date.checked_sub_days(Days::new(since_monday))
            }
            Self::Month => date.with_day(1),
            Self::Year => date.with_ordinal(1),
        }
        .unwrap_or(date)
    }

    fn next(self, start: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Day => start.succ_opt(),
            Self::Week => start.checked_add_days(Days::new(7)),
            Self::Month => start.checked_add_months(Months::new(1)),
            Self::Year => start.checked_add_months(Months::new(12)),
        }
    }

    /// Noun for one bar, such as "day".
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    /// Short axis label for the bar that starts at `start`. Unique within one chart.
    fn axis_label(self, start: NaiveDate) -> String {
        match self {
            Self::Day => start.format("%b %-d").to_string(),
            // Two years of weeks can hold the same day and month twice.
            Self::Week => start.format("%b %-d, %Y").to_string(),
            Self::Month => start.format("%b %Y").to_string(),
            Self::Year => start.format("%Y").to_string(),
        }
    }

    /// Full name of the bar that starts at `start`, such as "Week of Dec 21, 2026".
    fn full_label(self, start: NaiveDate) -> String {
        match self {
            Self::Day => start.format("%a, %b %-d, %Y").to_string(),
            Self::Week => start.format("Week of %b %-d, %Y").to_string(),
            Self::Month | Self::Year => self.axis_label(start),
        }
    }
}

/// Usage in one chart bar.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageBucket {
    /// First day of the bar's day, week, month, or year, or the first day with usage if
    /// `later_than_today` is set.
    pub start: NaiveDate,
    /// Whether the bar holds all usage dated after today, which a wrong clock can cause.
    pub later_than_today: bool,
    pub totals: UsageTotals,
    pub by_provider: Vec<(ProviderKind, UsageTotals)>,
}

impl UsageBucket {
    fn empty(start: NaiveDate) -> Self {
        Self {
            start,
            later_than_today: false,
            totals: UsageTotals::default(),
            by_provider: Vec::new(),
        }
    }

    /// Short axis label in a chart with this `step`. Unique within one chart.
    #[must_use]
    pub fn axis_label(&self, step: ChartStep) -> String {
        if self.later_than_today {
            "Later".to_owned()
        } else {
            step.axis_label(self.start)
        }
    }

    /// Full name in a chart with this `step`, such as "Week of Dec 21, 2026".
    #[must_use]
    pub fn full_label(&self, step: ChartStep) -> String {
        if self.later_than_today {
            "Later than today".to_owned()
        } else {
            step.full_label(self.start)
        }
    }
}

/// Usage over time, ready to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageChart {
    pub step: ChartStep,
    /// Oldest first. A bar for usage dated after today comes last.
    pub buckets: Vec<UsageBucket>,
}

/// Subtotal of all models of one provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderCostBreakdown {
    pub provider_kind: ProviderKind,
    pub totals: UsageTotals,
    /// Highest spend first, as in [`CostSummary::by_model`].
    pub models: Vec<ModelCostBreakdown>,
}

impl CostSummary {
    /// Groups the per-model rows by provider, highest spend first. Each subtotal is the sum
    /// of its model rows.
    #[must_use]
    pub fn by_provider(&self) -> Vec<ProviderCostBreakdown> {
        let mut providers: Vec<ProviderCostBreakdown> = Vec::new();
        for model in &self.by_model {
            let index = providers
                .iter()
                .position(|p| p.provider_kind == model.provider_kind)
                .unwrap_or_else(|| {
                    providers.push(ProviderCostBreakdown {
                        provider_kind: model.provider_kind,
                        totals: UsageTotals::default(),
                        models: Vec::new(),
                    });
                    providers.len() - 1
                });
            providers[index].totals.add(&model.totals());
            providers[index].models.push(model.clone());
        }
        // The sort is stable, so providers with equal spend keep the order of their first model.
        providers.sort_by(|a, b| b.totals.cost_usd.total_cmp(&a.totals.cost_usd));
        providers
    }

    /// Sums daily rows per model, so a summary and a daily view of the same rows always agree.
    #[must_use]
    pub fn from_daily_rows(rows: &[DailyUsageRow]) -> Self {
        let mut by_model: BTreeMap<(ProviderKind, &str), UsageTotals> = BTreeMap::new();
        for row in rows {
            by_model
                .entry((row.provider_kind, &row.model_id))
                .or_default()
                .add(&row.totals);
        }
        Self::from_breakdowns(
            by_model
                .into_iter()
                .map(|((provider_kind, model_id), totals)| ModelCostBreakdown {
                    provider_kind,
                    model_id: model_id.to_owned(),
                    request_count: totals.request_count,
                    unpriced_requests: totals.unpriced_requests,
                    usage: totals.usage,
                    cost_usd: totals.cost_usd,
                })
                .collect(),
        )
    }
}

/// UTC offsets that apply between `start` and `end`, each with the time from which it applies.
/// The first entry covers everything before the second, so the list is never empty.
///
/// `offset_at` gives the time zone's offset at an instant. Offsets change a few times a year at
/// most, so this looks at one instant per day and then narrows each change down to the second.
pub fn utc_offsets_between(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    offset_at: impl Fn(DateTime<Utc>) -> FixedOffset,
) -> Vec<(DateTime<Utc>, FixedOffset)> {
    /// Bounds the search if a damaged entry has an absurd date. Later dates use the last offset.
    const MAX_SEARCH_DAYS: i64 = 100 * 366;

    let latest_start = DateTime::UNIX_EPOCH + Duration::days(MAX_SEARCH_DAYS);
    let start = start.clamp(DateTime::UNIX_EPOCH, latest_start);
    let end = end.min(start + Duration::days(MAX_SEARCH_DAYS));
    let mut current = offset_at(start);
    let mut offsets = vec![(start, current)];
    let mut before = start;
    while before < end {
        let after = before + Duration::days(1);
        let next = offset_at(after);
        if next != current {
            let (mut old, mut new) = (before, after);
            while new - old > Duration::seconds(1) {
                let middle = old + Duration::seconds((new - old).num_seconds() / 2);
                if offset_at(middle) == current {
                    old = middle;
                } else {
                    new = middle;
                }
            }
            // Offsets change on whole seconds, and `start` may lie between two.
            let change = DateTime::from_timestamp(new.timestamp(), 0).unwrap_or(new);
            offsets.push((change, next));
            current = next;
        }
        before = after;
    }
    offsets
}

/// Default name of a usage export for `period`, made on `today`.
#[must_use]
pub fn usage_csv_file_name(period: CostPeriod, today: NaiveDate) -> String {
    let period = match period {
        CostPeriod::Last7Days => "last-7-days",
        CostPeriod::Last30Days => "last-30-days",
        CostPeriod::ThisMonth => "this-month",
        CostPeriod::AllTime => "all-time",
    };
    format!("shale-usage-{period}-{today}.csv")
}

/// Header of [`usage_csv`].
pub const USAGE_CSV_HEADER: &str = "date,provider,model,requests,requests_with_unknown_cost,\
input_tokens,output_tokens,reasoning_tokens,cached_tokens,cache_creation_tokens,known_cost_usd";

/// Formats daily usage as CSV (RFC 4180, UTF-8), one line per day, provider, and model.
///
/// `known_cost_usd` is empty if the cost of all requests of a line is unknown. If only some are
/// unknown, it holds the known part and `requests_with_unknown_cost` says how many are missing.
#[must_use]
pub fn usage_csv(rows: &[DailyUsageRow]) -> String {
    use std::fmt::Write as _;

    let mut csv = format!("{USAGE_CSV_HEADER}\r\n");
    for row in rows {
        let totals = &row.totals;
        let usage = &totals.usage;
        let cost = match totals.cost_knowledge() {
            CostKnowledge::Unknown => String::new(),
            CostKnowledge::Known | CostKnowledge::AtLeast => totals.cost_usd.to_string(),
        };
        // Writing to a `String` cannot fail.
        let _ = write!(
            csv,
            "{},{},{},{},{},{},{},{},{},{},{cost}\r\n",
            row.date.format("%Y-%m-%d"),
            csv_text(row.provider_kind.display_name()),
            csv_text(&row.model_id),
            totals.request_count,
            totals.unpriced_requests,
            usage.input_tokens,
            usage.output_tokens,
            usage.reasoning_tokens,
            usage.cached_tokens,
            usage.cache_creation_tokens,
        );
    }
    csv
}

/// Quotes a text field, and puts an apostrophe before text that a spreadsheet could run as a
/// formula. Model names come from servers, so they are not trusted.
///
/// Text that already starts with an apostrophe gets a second one, so removing one leading
/// apostrophe always gives back the original.
fn csv_text(text: &str) -> String {
    // Some spreadsheets skip leading spaces, and East Asian versions accept full-width signs.
    let first = text.trim_start_matches(' ').chars().next();
    let is_risky = matches!(
        first,
        Some('=' | '+' | '-' | '@' | '\t' | '\r' | '\n' | '\'' | '＝' | '＋' | '－' | '＠')
    );
    let guard = if is_risky { "'" } else { "" };
    if is_risky || text.contains([',', '"', '\r', '\n', ';', '\t']) {
        format!("\"{guard}{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn totals(requests: u64, input_tokens: u64, cost_usd: Option<f64>) -> UsageTotals {
        let usage = TokenUsage {
            input_tokens,
            ..TokenUsage::default()
        };
        UsageTotals::of_requests(requests, usage, cost_usd)
    }

    fn row(date: &str, kind: ProviderKind, model: &str, totals: UsageTotals) -> DailyUsageRow {
        DailyUsageRow {
            date: day(date),
            provider_kind: kind,
            model_id: model.into(),
            totals,
        }
    }

    /// Minimal RFC 4180 reader, written separately from the writer.
    fn read_csv(text: &str) -> Vec<Vec<String>> {
        let (mut records, mut record, mut field) = (Vec::new(), Vec::new(), String::new());
        let mut quoted = false;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' if quoted && chars.peek() == Some(&'"') => {
                    field.push('"');
                    chars.next();
                }
                '"' => quoted = !quoted,
                ',' if !quoted => record.push(std::mem::take(&mut field)),
                '\r' if !quoted => {}
                '\n' if !quoted => {
                    record.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut record));
                }
                other => field.push(other),
            }
        }
        assert!(!quoted && field.is_empty() && record.is_empty());
        records
    }

    #[test]
    fn provider_subtotals_are_the_sum_of_their_model_rows() {
        let summary = CostSummary::from_daily_rows(&[
            row(
                "2026-12-01",
                ProviderKind::Anthropic,
                "a",
                totals(1, 10, Some(1.5)),
            ),
            row(
                "2026-12-02",
                ProviderKind::Anthropic,
                "a",
                totals(2, 20, Some(0.5)),
            ),
            row(
                "2026-12-02",
                ProviderKind::Anthropic,
                "b",
                totals(1, 5, None),
            ),
            row(
                "2026-12-02",
                ProviderKind::OpenAi,
                "c",
                totals(1, 7, Some(3.0)),
            ),
        ]);
        let providers = summary.by_provider();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].provider_kind, ProviderKind::OpenAi);
        let anthropic = &providers[1];
        assert_eq!(anthropic.models.len(), 2);
        assert_eq!(anthropic.totals.request_count, 4);
        assert_eq!(anthropic.totals.usage.input_tokens, 35);
        assert_eq!(anthropic.totals.cost_usd, 2.0);
        assert_eq!(anthropic.totals.cost_knowledge(), CostKnowledge::AtLeast);
        let sum: f64 = providers.iter().map(|p| p.totals.cost_usd).sum();
        assert_eq!(sum, summary.total_cost_usd);
    }

    #[test]
    fn unknown_cost_is_told_apart_from_zero_cost() {
        assert_eq!(
            totals(1, 1, Some(0.0)).cost_knowledge(),
            CostKnowledge::Known
        );
        assert_eq!(totals(1, 1, None).cost_knowledge(), CostKnowledge::Unknown);
        assert_eq!(
            UsageTotals::default().cost_knowledge(),
            CostKnowledge::Known
        );
    }

    #[test]
    fn chart_fills_empty_days_and_adds_up_providers() {
        let by_day = UsageByDay::from_rows(
            &[
                row(
                    "2026-12-03",
                    ProviderKind::OpenAi,
                    "a",
                    totals(1, 1, Some(1.0)),
                ),
                row(
                    "2026-12-03",
                    ProviderKind::OpenAi,
                    "b",
                    totals(1, 1, Some(2.0)),
                ),
                row("2026-12-03", ProviderKind::Google, "c", totals(1, 1, None)),
            ],
            Some(day("2026-12-01")),
            day("2026-12-05"),
        );
        assert_eq!(by_day.entries().len(), 2);
        let chart = by_day.chart();
        assert_eq!(chart.step, ChartStep::Day);
        assert_eq!(chart.buckets.len(), 5);
        assert_eq!(chart.buckets[2].totals.cost_usd, 3.0);
        assert_eq!(chart.buckets[2].totals.request_count, 3);
        assert_eq!(chart.buckets[2].by_provider.len(), 2);
        assert_eq!(chart.buckets[4].totals, UsageTotals::default());
    }

    #[test]
    fn long_ranges_use_longer_steps_and_unique_labels() {
        for (start, step, max_bars) in [
            ("2026-09-23", ChartStep::Day, 93),
            ("2025-01-01", ChartStep::Week, 106),
            ("2018-01-15", ChartStep::Month, 122),
            ("1970-01-01", ChartStep::Year, 57),
        ] {
            let rows = [row(
                start,
                ProviderKind::OpenAi,
                "a",
                totals(1, 1, Some(1.0)),
            )];
            let chart = UsageByDay::from_rows(&rows, None, day("2026-12-24")).chart();
            assert_eq!(chart.step, step);
            assert!(chart.buckets.len() <= max_bars, "{}", chart.buckets.len());
            assert_eq!(chart.buckets[0].totals.request_count, 1);
            let labels: std::collections::HashSet<_> = chart
                .buckets
                .iter()
                .map(|bucket| bucket.axis_label(step))
                .collect();
            assert_eq!(labels.len(), chart.buckets.len());
        }
    }

    /// The clock was a year ahead for one reply, whose entry stays in the ledger.
    #[test]
    fn usage_dated_after_today_never_stretches_the_axis() {
        let today = day("2026-12-24");
        let rows = [
            row(
                "2026-12-20",
                ProviderKind::OpenAi,
                "a",
                totals(1, 1, Some(1.0)),
            ),
            row(
                "2027-12-24",
                ProviderKind::OpenAi,
                "a",
                totals(2, 1, Some(2.0)),
            ),
            row("2099-12-24", ProviderKind::Google, "b", totals(1, 1, None)),
        ];
        // The last 7 days start on the 17th, at the current time of day.
        for (range_start, bars) in [(Some(day("2026-12-17")), 8), (None, 5)] {
            let chart = UsageByDay::from_rows(&rows, range_start, today).chart();
            assert_eq!(chart.step, ChartStep::Day);
            assert_eq!(chart.buckets.len(), bars + 1);
            assert_eq!(chart.buckets[bars - 1].start, today);
            assert!(chart.buckets[..bars].iter().all(|b| !b.later_than_today));

            let later = &chart.buckets[bars];
            assert!(later.later_than_today);
            assert_eq!(later.full_label(chart.step), "Later than today");
            assert_eq!(later.totals.request_count, 3);
            assert_eq!(later.by_provider.len(), 2);
            let sum: f64 = chart.buckets.iter().map(|b| b.totals.cost_usd).sum();
            assert_eq!(sum, CostSummary::from_daily_rows(&rows).total_cost_usd);
        }
    }

    #[test]
    fn today_moves_on_at_midnight_and_back_when_the_clock_is_corrected() {
        let mut by_day = UsageByDay::from_rows(&[], Some(day("2026-12-22")), day("2026-12-24"));
        by_day.set_today(day("2026-12-25"));
        by_day.add(day("2026-12-25"), ProviderKind::OpenAi, &totals(1, 1, None));
        let chart = by_day.chart();
        assert_eq!(chart.buckets.len(), 4);
        assert!(!chart.buckets[3].later_than_today);

        by_day.set_today(day("2026-12-20"));
        let chart = by_day.chart();
        assert_eq!(chart.buckets.len(), 2);
        assert_eq!(chart.buckets[0].start, day("2026-12-20"));
        assert!(chart.buckets[1].later_than_today);
    }

    #[test]
    fn absurd_dates_do_not_create_endless_bars() {
        let mut by_day = UsageByDay::from_rows(&[], None, day("2026-12-24"));
        by_day.add(NaiveDate::MAX, ProviderKind::OpenAi, &totals(1, 1, None));
        by_day.add(NaiveDate::MIN, ProviderKind::OpenAi, &totals(1, 1, None));
        assert_eq!(by_day.chart().buckets.len(), 2);
    }

    #[test]
    fn offset_changes_are_found_to_the_second() {
        let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        let summer = FixedOffset::east_opt(7200).unwrap();
        let winter = FixedOffset::east_opt(3600).unwrap();
        let (spring, autumn) = (at("2026-03-29T01:00:00Z"), at("2026-10-25T01:00:00Z"));
        let offsets = utc_offsets_between(
            at("2026-01-01T12:34:56.789Z"),
            at("2026-12-24T00:00:00Z"),
            |instant| {
                if instant >= spring && instant < autumn {
                    summer
                } else {
                    winter
                }
            },
        );
        assert_eq!(offsets[1..], [(spring, summer), (autumn, winter)]);
        assert_eq!(offsets[0].1, winter);
    }

    #[test]
    fn csv_round_trips_including_awkward_model_names() {
        let names = [
            "gpt-5.4",
            "org/model, \"large\"",
            "=HYPERLINK(\"http://example.com\",\"x\")",
            "+1",
            "-1",
            "@SUM(A1)",
            "\t=1",
            " =1",
            "＝1",
            "'quoted",
            "line\r\nbreak",
        ];
        let rows: Vec<_> = names
            .iter()
            .map(|name| {
                row(
                    "2026-12-24",
                    ProviderKind::OpenAiCompatible,
                    name,
                    totals(3, 1_234_567, Some(0.000_000_1)),
                )
            })
            .collect();
        let records = read_csv(&usage_csv(&rows));
        assert_eq!(records[0].join(","), USAGE_CSV_HEADER);
        assert_eq!(records.len(), names.len() + 1);
        for (record, name) in records[1..].iter().zip(names) {
            assert_eq!(record.len(), records[0].len());
            assert_eq!(record[0], "2026-12-24");
            let model = &record[2];
            assert!(
                !model
                    .trim_start_matches(' ')
                    .starts_with(['=', '+', '-', '@', '\t', '＝']),
                "{model:?} could run as a formula"
            );
            assert_eq!(model.strip_prefix('\'').unwrap_or(model), name);
            assert_eq!(record[5], "1234567");
            assert_eq!(record[10].parse::<f64>().unwrap(), 0.000_000_1);
        }
    }

    #[test]
    fn csv_leaves_unknown_cost_empty_and_writes_zero_for_free_models() {
        let mut partly = totals(1, 1, Some(0.25));
        partly.add(&totals(1, 1, None));
        let records = read_csv(&usage_csv(&[
            row(
                "2026-12-24",
                ProviderKind::OpenAi,
                "unlisted",
                totals(2, 1, None),
            ),
            row(
                "2026-12-24",
                ProviderKind::Ollama,
                "local",
                totals(1, 1, Some(0.0)),
            ),
            row("2026-12-24", ProviderKind::OpenAi, "mixed", partly),
        ]));
        let cost_columns: Vec<_> = records[1..]
            .iter()
            .map(|record| (record[4].as_str(), record[10].as_str()))
            .collect();
        assert_eq!(cost_columns, [("2", ""), ("0", "0"), ("1", "0.25")]);
    }
}
