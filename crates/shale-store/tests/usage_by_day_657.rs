//! Issue #657: usage per local calendar day, provider, and model.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Duration, FixedOffset, Utc};
use rusqlite::{Connection, params};
use shale_core::usage_by_day::{DailyUsageRow, UsageByDay};
use shale_core::{CostPeriod, CostSummary, ProviderKind, TokenUsage, UsageRecord, UsageSource};
use shale_store::{MemorySecretStore, Store};
use tempfile::tempdir;

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

fn record(store: &Store, time: &str, kind: ProviderKind, model: &str, cost_usd: Option<f64>) {
    store
        .record_usage(&UsageRecord {
            source: UsageSource::Chat,
            provider_kind: kind,
            model_id: model.into(),
            occurred_at: at(time),
            usage: TokenUsage {
                input_tokens: 1_000_000,
                ..TokenUsage::default()
            },
            generated_images: 0,
            cost_usd,
            pricing: None,
        })
        .unwrap();
}

fn days(rows: &[DailyUsageRow]) -> Vec<(String, ProviderKind, u64, f64)> {
    rows.iter()
        .map(|row| {
            let totals = &row.totals;
            (
                row.date.to_string(),
                row.provider_kind,
                totals.request_count,
                totals.cost_usd,
            )
        })
        .collect()
}

fn hours(offset: i32) -> FixedOffset {
    FixedOffset::east_opt(offset * 3600).unwrap()
}

/// Central European time in 2026: UTC+2 from 29 March to 25 October, otherwise UTC+1.
fn central_europe(instant: DateTime<Utc>) -> FixedOffset {
    let summer = at("2026-03-29T01:00:00Z")..at("2026-10-25T01:00:00Z");
    hours(if summer.contains(&instant) { 2 } else { 1 })
}

#[test]
fn three_days_and_two_providers_in_a_zone_behind_utc() {
    use ProviderKind::{Anthropic, OpenAi};
    let store = mem_store();
    // UTC-5: the first entry still belongs to 9 March for the user.
    record(&store, "2026-03-10T04:59:59Z", OpenAi, "a", Some(1.0));
    record(&store, "2026-03-10T05:00:00Z", OpenAi, "a", Some(2.0));
    record(&store, "2026-03-11T04:30:00Z", OpenAi, "b", Some(4.0));
    record(&store, "2026-03-10T20:00:00Z", Anthropic, "c", Some(8.0));
    record(&store, "2026-03-11T05:00:00Z", Anthropic, "c", Some(16.0));

    let rows = store.daily_usage(None, |_| hours(-5)).unwrap();
    let by_day = UsageByDay::from_rows(&rows, None, "2026-03-12".parse().unwrap());
    let actual: Vec<_> = by_day
        .entries()
        .iter()
        .map(|e| (e.date.to_string(), e.provider_kind, e.totals.cost_usd))
        .collect();
    assert_eq!(
        actual,
        [
            ("2026-03-09".to_owned(), OpenAi, 1.0),
            ("2026-03-10".to_owned(), OpenAi, 6.0),
            ("2026-03-10".to_owned(), Anthropic, 8.0),
            ("2026-03-11".to_owned(), Anthropic, 16.0),
        ]
    );
    assert_eq!(rows.len(), 5, "models stay apart: {rows:?}");
}

#[test]
fn days_stay_right_across_daylight_saving_changes() {
    let store = mem_store();
    let kind = ProviderKind::OpenAi;
    // Winter: midnight is 23:00 UTC. Summer: midnight is 22:00 UTC.
    record(&store, "2026-03-28T22:30:00Z", kind, "m", Some(1.0)); // 28th 23:30
    record(&store, "2026-03-28T23:30:00Z", kind, "m", Some(2.0)); // 29th 00:30, clocks change today
    record(&store, "2026-03-29T21:30:00Z", kind, "m", Some(4.0)); // 29th 23:30
    record(&store, "2026-03-29T22:30:00Z", kind, "m", Some(8.0)); // 30th 00:30
    record(&store, "2026-10-24T22:30:00Z", kind, "m", Some(16.0)); // 25th 00:30, clocks change today
    record(&store, "2026-10-25T22:30:00Z", kind, "m", Some(32.0)); // 25th 23:30
    record(&store, "2026-10-25T23:30:00Z", kind, "m", Some(64.0)); // 26th 00:30

    let rows = store.daily_usage(None, central_europe).unwrap();
    assert_eq!(
        days(&rows),
        [
            ("2026-03-28".to_owned(), kind, 1, 1.0),
            ("2026-03-29".to_owned(), kind, 2, 6.0),
            ("2026-03-30".to_owned(), kind, 1, 8.0),
            ("2026-10-25".to_owned(), kind, 2, 48.0),
            ("2026-10-26".to_owned(), kind, 1, 64.0),
        ]
    );
}

/// The daily rows must add up to the figures of the total and the budget, including entries
/// priced from the table on both sides of a price change and entries without a price.
#[test]
fn daily_rows_add_up_to_the_cost_summary_of_every_period() {
    let store = mem_store();
    let google = ProviderKind::Google;
    // `gemini-2.5-pro` changes its price at 2026-12-01T00:00Z, in the middle of a local day.
    record(
        &store,
        "2026-11-30T23:30:00Z",
        google,
        "gemini-2.5-pro",
        None,
    );
    record(
        &store,
        "2026-12-01T00:30:00Z",
        google,
        "gemini-2.5-pro",
        None,
    );
    record(
        &store,
        "2026-12-20T12:00:00Z",
        google,
        "no-such-model",
        None,
    );
    record(
        &store,
        "2026-12-23T12:00:00Z",
        google,
        "gemini-2.5-pro",
        Some(0.5),
    );
    record(
        &store,
        "2026-12-23T13:00:00Z",
        ProviderKind::Ollama,
        "local",
        Some(0.0),
    );

    let now = at("2026-12-24T10:00:00Z");
    for period in [
        CostPeriod::Last7Days,
        CostPeriod::Last30Days,
        CostPeriod::ThisMonth,
        CostPeriod::AllTime,
    ] {
        let expected = store.compute_cost_summary_for_period(period, now).unwrap();
        let rows = store
            .daily_usage(period.since(now), central_europe)
            .unwrap();
        // One pass for two periods gives the same days as one pass for each.
        let month = CostPeriod::ThisMonth.since(now);
        let [both, month_rows] = store
            .daily_usage_of([period.since(now), month], central_europe)
            .unwrap();
        assert_eq!(days(&both), days(&rows));
        assert_eq!(
            days(&month_rows),
            days(&store.daily_usage(month, central_europe).unwrap())
        );
        let actual = CostSummary::from_daily_rows(&rows);
        assert!((actual.total_cost_usd - expected.total_cost_usd).abs() < 1e-9);
        assert_eq!(actual.total_requests, expected.total_requests);
        assert_eq!(actual.unpriced_requests, expected.unpriced_requests);
        assert_eq!(actual.total_usage, expected.total_usage);
        assert_eq!(actual.by_model.len(), expected.by_model.len());
    }

    let rows = store.daily_usage(None, central_europe).unwrap();
    let first = &rows[0];
    assert_eq!(first.date.to_string(), "2026-12-01");
    assert_eq!(first.totals.request_count, 2);
    // One million input tokens at $1.25 and one million at $0.75.
    assert!((first.totals.cost_usd - 2.0).abs() < 1e-9);
    let unknown = rows.iter().find(|r| r.model_id == "no-such-model").unwrap();
    assert_eq!(unknown.totals.unpriced_requests, 1);
}

#[test]
fn an_empty_ledger_and_damaged_times_are_not_errors() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("usage.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    assert!(store.daily_usage(None, central_europe).unwrap().is_empty());

    let conn = Connection::open(&path).unwrap();
    // A reset clock west of Greenwich falls on the last day of 1969.
    for micros in [i64::MIN, 0, i64::MAX] {
        conn.execute(
            "INSERT INTO usage_ledger (source, provider_id, model_id, occurred_at, cost_usd)
             VALUES ('chat', 'open_ai', 'm', ?1, 1.0)",
            params![micros],
        )
        .unwrap();
    }
    let rows = store.daily_usage(None, |_| hours(-5)).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].date.to_string(), "1969-12-31");
    let by_day = UsageByDay::from_rows(&rows, None, "2026-12-24".parse().unwrap());
    let chart_total: f64 = by_day
        .chart()
        .buckets
        .iter()
        .map(|bucket| bucket.totals.cost_usd)
        .sum();
    assert_eq!(chart_total, 3.0);
}

const RELEASE_P50_BUDGET_MS: f64 = 50.0;

/// Processor time used by the calling thread, in milliseconds. Unlike the wall time, it hardly
/// depends on what else the machine is doing.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
fn thread_cpu_ms() -> Option<f64> {
    #[repr(C)]
    struct Timespec {
        seconds: i64,
        nanoseconds: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }
    const CLOCK_THREAD_CPUTIME_ID: i32 = if cfg!(target_os = "macos") { 16 } else { 3 };

    let mut time = Timespec {
        seconds: 0,
        nanoseconds: 0,
    };
    // SAFETY: `time` is a valid `timespec` of a 64-bit system for the whole call.
    let status = unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut time) };
    (status == 0).then(|| time.seconds as f64 * 1000.0 + time.nanoseconds as f64 / 1e6)
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
)))]
fn thread_cpu_ms() -> Option<f64> {
    None
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// Run on an idle machine with:
/// `cargo test --release --locked -p shale-store --test usage_by_day_657 -- --ignored --nocapture`
#[test]
#[ignore = "release latency benchmark"]
fn daily_usage_of_100k_entries_stays_within_budget() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("usage.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let end = at("2026-12-24T00:00:00Z");
    let start = end - Duration::days(730);
    // 100,000 entries over two years, five providers, 20 models, and half without a stored cost.
    Connection::open(&path)
        .unwrap()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 99999)
             INSERT INTO usage_ledger (source, provider_id, model_id, occurred_at,
                                       input_tokens, output_tokens, cost_usd)
             SELECT 'chat',
                    CASE i % 5 WHEN 0 THEN 'open_ai' WHEN 1 THEN 'anthropic' WHEN 2 THEN 'google'
                               WHEN 3 THEN 'open_router' ELSE 'ollama' END,
                    'model-' || (i % 20), ?1 + i * ((?2 - ?1) / 100000), 1000 + i % 500, 200,
                    CASE WHEN i % 2 = 0 THEN 0.01 END
             FROM n",
            params![start.timestamp_micros(), end.timestamp_micros()],
        )
        .unwrap();

    let mut times_ms = Vec::new();
    let mut cpu_times_ms = Vec::new();
    for _ in 0..25 {
        let cpu_started = thread_cpu_ms();
        let started = Instant::now();
        let rows = store.daily_usage(None, central_europe).unwrap();
        let chart = UsageByDay::from_rows(&rows, None, end.date_naive()).chart();
        times_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if let (Some(started), Some(ended)) = (cpu_started, thread_cpu_ms()) {
            cpu_times_ms.push(ended - started);
        }
        let requests: u64 = chart.buckets.iter().map(|b| b.totals.request_count).sum();
        assert_eq!(requests, 100_000);
    }
    let max = times_ms.iter().copied().fold(0.0, f64::max);
    let p50 = median(times_ms);
    let cpu = if cpu_times_ms.is_empty() {
        "not measured".to_owned()
    } else {
        format!("p50={:.1}ms", median(cpu_times_ms))
    };
    eprintln!("daily usage of 100k entries: wall p50={p50:.1}ms max={max:.1}ms, processor {cpu}");
    assert!(p50 < RELEASE_P50_BUDGET_MS, "p50 {p50:.1}ms");
}
