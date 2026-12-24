//! Relative regression check: runs the `shale-bench` of `main` and the one of a pull request in
//! turn on the same machine and compares their median latencies.
//!
//! Results stored from an earlier run are not comparable: GitHub-hosted runners differ by up to
//! a factor of two. Two binaries that take turns in one job share the machine and its load.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::runner::{CiRunConfig, bench_conversation_tree, bench_sqlite_fts5};
use crate::ui_gates::bench_headless_ui_gates;

/// Raise this number when a change alters what a metric measures, for example its corpus.
/// Results of different revisions are not compared.
pub const WORKLOAD_REVISION: u32 = 1;

/// Rounds in which each binary runs once.
pub const DEFAULT_REGRESSION_ROUNDS: usize = 5;
/// Slowdown of the median, in percent, above which a metric can count as a regression.
pub const DEFAULT_MAX_SLOWDOWN_PCT: f64 = 25.0;
/// Highest chance that equal binaries give a result like this one. With five rounds, 5 of the 25
/// pairs may be out of order (`p = 0.075`), so one disturbed round of `main` cannot hide a
/// regression. The slowdown of the shortest medians is the second, independent condition.
const MAX_P_VALUE: f64 = 0.1;
/// Smaller differences cannot be noticed, and timers and caches disturb them most.
const MIN_SLOWDOWN_MS: f64 = 0.05;

/// Median latencies of one run, by metric name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencySamples {
    pub workload_revision: u32,
    pub p50_ms: BTreeMap<String, f64>,
}

/// Runs each latency workload once, with fewer samples than the gates, because the comparison
/// repeats the whole run.
pub fn measure_latency_samples(messages: usize) -> Result<LatencySamples> {
    let mut config = CiRunConfig::default().with_message_scale(messages);
    config.latency_passes = 1;
    config.ui_scroll_rows = 0;
    config.ui_token_samples = config.ui_token_samples.min(40);
    config.ui_keystroke_samples = config.ui_keystroke_samples.min(60);

    let mut p50_ms = BTreeMap::new();
    let (load, switch) = bench_conversation_tree(&config)?;
    for gate in [load, switch] {
        let stats = gate.stats.context("tree gates always have samples")?;
        p50_ms.insert(gate.gate_id, stats.p50);
    }
    let (_, mut buckets) = bench_sqlite_fts5(&config)?;
    buckets.extend(bench_headless_ui_gates(&config)?.buckets);
    for bucket in buckets {
        p50_ms.insert(
            format!("{}: {}", bucket.gate_id, bucket.name),
            bucket.stats.p50,
        );
    }
    Ok(LatencySamples {
        workload_revision: WORKLOAD_REVISION,
        p50_ms,
    })
}

/// Settings of [`run_regression_check`].
#[derive(Debug, Clone)]
pub struct RegressionConfig {
    /// `shale-bench` built from `main`.
    pub baseline: PathBuf,
    /// `shale-bench` with the change.
    pub candidate: PathBuf,
    pub rounds: usize,
    pub messages: usize,
    pub max_slowdown_pct: f64,
}

/// Comparison of one metric.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricComparison {
    pub metric: String,
    /// Shortest median of all rounds, which the load of the machine disturbs least.
    pub baseline_ms: f64,
    pub candidate_ms: f64,
    pub slowdown_pct: f64,
    pub p_value: f64,
    pub regressed: bool,
}

/// Outcome of [`run_regression_check`].
#[derive(Debug, Clone, PartialEq)]
pub enum RegressionReport {
    Compared(Vec<MetricComparison>),
    /// The two binaries measure different workloads.
    DifferentWorkloads {
        baseline: u32,
        candidate: u32,
    },
}

impl RegressionReport {
    /// Returns `true` if any metric regressed.
    #[must_use]
    pub fn has_regressions(&self) -> bool {
        matches!(self, Self::Compared(metrics) if metrics.iter().any(|metric| metric.regressed))
    }
}

/// Runs both binaries `rounds` times in alternating order and compares every shared metric.
pub fn run_regression_check(config: &RegressionConfig) -> Result<RegressionReport> {
    let rounds = config.rounds.max(1);
    let temp_dir = TempDir::new().context("failed to create a directory for latency samples")?;
    let out_path = temp_dir.path().join("samples.json");
    let mut baseline_runs = Vec::with_capacity(rounds);
    let mut candidate_runs = Vec::with_capacity(rounds);

    for round in 0..rounds {
        // Swap the order each round, so that load that rises or falls hits both binaries.
        let mut order = [
            (&config.baseline, &mut baseline_runs),
            (&config.candidate, &mut candidate_runs),
        ];
        if round % 2 == 1 {
            order.reverse();
        }
        for (binary, runs) in order {
            runs.push(sample_binary(binary, config.messages, &out_path)?);
        }
        if let (Some(baseline), Some(candidate)) = (baseline_runs.first(), candidate_runs.first())
            && baseline.workload_revision != candidate.workload_revision
        {
            return Ok(RegressionReport::DifferentWorkloads {
                baseline: baseline.workload_revision,
                candidate: candidate.workload_revision,
            });
        }
    }
    Ok(RegressionReport::Compared(compare_runs(
        &baseline_runs,
        &candidate_runs,
        config.max_slowdown_pct,
    )))
}

fn sample_binary(binary: &Path, messages: usize, out_path: &Path) -> Result<LatencySamples> {
    let status = Command::new(binary)
        .args(["latency-samples", "--messages"])
        .arg(messages.to_string())
        .arg("--out-json")
        .arg(out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .with_context(|| format!("failed to start {}", binary.display()))?;
    ensure!(
        status.success(),
        "{} latency-samples ended with {status}",
        binary.display()
    );
    let json = fs::read(out_path)
        .with_context(|| format!("failed reading the samples of {}", binary.display()))?;
    fs::remove_file(out_path).context("failed to remove the samples of the last run")?;
    serde_json::from_slice(&json)
        .with_context(|| format!("invalid samples from {}", binary.display()))
}

/// Compares the metrics that every run of both binaries has.
fn compare_runs(
    baseline_runs: &[LatencySamples],
    candidate_runs: &[LatencySamples],
    max_slowdown_pct: f64,
) -> Vec<MetricComparison> {
    let Some(first) = candidate_runs.first() else {
        return Vec::new();
    };
    let values = |runs: &[LatencySamples], metric: &str| -> Option<Vec<f64>> {
        runs.iter()
            .map(|run| run.p50_ms.get(metric).copied())
            .collect()
    };
    first
        .p50_ms
        .keys()
        .filter_map(|metric| {
            let baseline = values(baseline_runs, metric)?;
            let candidate = values(candidate_runs, metric)?;
            Some(compare_metric(
                metric,
                &baseline,
                &candidate,
                max_slowdown_pct,
            ))
        })
        .collect()
}

fn compare_metric(
    metric: &str,
    baseline: &[f64],
    candidate: &[f64],
    max_slowdown_pct: f64,
) -> MetricComparison {
    let shortest = |values: &[f64]| values.iter().copied().fold(f64::INFINITY, f64::min);
    let baseline_ms = shortest(baseline);
    let candidate_ms = shortest(candidate);
    let slowdown_pct = (candidate_ms / baseline_ms - 1.0) * 100.0;
    let p_value = slower_by_chance(baseline, candidate);
    MetricComparison {
        metric: metric.to_owned(),
        baseline_ms,
        candidate_ms,
        slowdown_pct,
        p_value,
        // The size of the slowdown and its reliability must both be clear.
        regressed: slowdown_pct > max_slowdown_pct
            && candidate_ms - baseline_ms > MIN_SLOWDOWN_MS
            && p_value <= MAX_P_VALUE,
    }
}

/// One-sided exact Mann-Whitney test: the chance that `candidate` is at least this much slower
/// than `baseline` if both come from the same distribution. Equal values count as not slower.
fn slower_by_chance(baseline: &[f64], candidate: &[f64]) -> f64 {
    let not_slower = candidate
        .iter()
        .map(|c| baseline.iter().filter(|b| c <= *b).count())
        .sum::<usize>();
    let as_extreme: u64 = (0..=not_slower)
        .map(|pairs| orders_with_pairs(baseline.len(), candidate.len(), pairs))
        .sum();
    let all: u64 = (0..=baseline.len() * candidate.len())
        .map(|pairs| orders_with_pairs(baseline.len(), candidate.len(), pairs))
        .sum();
    as_extreme as f64 / all as f64
}

/// Counts the orders of `n` and `m` values in which exactly `pairs` pairs are out of order.
fn orders_with_pairs(n: usize, m: usize, pairs: usize) -> u64 {
    if n == 0 || m == 0 {
        return u64::from(pairs == 0);
    }
    let last_from_n = pairs
        .checked_sub(m)
        .map_or(0, |rest| orders_with_pairs(n - 1, m, rest));
    last_from_n + orders_with_pairs(n, m - 1, pairs)
}

/// Formats the comparison as a plain text table.
#[must_use]
pub fn format_regression_report(report: &RegressionReport) -> String {
    let metrics = match report {
        RegressionReport::DifferentWorkloads {
            baseline,
            candidate,
        } => {
            return format!(
                "NOT COMPARED: main measures workload revision {baseline}, this build revision {candidate}. Only the absolute ceilings apply until main has the new workload.\n"
            );
        }
        RegressionReport::Compared(metrics) => metrics,
    };
    let mut out = String::new();
    for metric in metrics {
        let _ = writeln!(
            out,
            "  [{}] {:<62} main {:>8.3} ms | this build {:>8.3} ms | {:>+6.1}% | p={:.3}",
            if metric.regressed { "SLOWER" } else { "ok    " },
            metric.metric,
            metric.baseline_ms,
            metric.candidate_ms,
            metric.slowdown_pct,
            metric.p_value
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: [f64; 5] = [4.0, 4.1, 4.4, 4.2, 9.0];

    fn compare(candidate: &[f64]) -> MetricComparison {
        compare_metric("scroll", &MAIN, candidate, DEFAULT_MAX_SLOWDOWN_PCT)
    }

    #[test]
    fn a_steady_slowdown_fails_although_it_is_far_below_the_ceiling() {
        // 6 ms stays below the 8.3 ms ceiling. One disturbed round on main must not hide it.
        let slower = compare(&[6.0, 6.1, 6.2, 6.0, 6.3]);
        assert!((slower.slowdown_pct - 50.0).abs() < 1e-6);
        assert!(slower.regressed, "{slower:?}");
    }

    #[test]
    fn noise_small_slowdowns_and_tiny_times_pass() {
        // Four of five rounds disturbed: the shortest round is as fast as main.
        assert!(!compare(&[12.0, 14.0, 4.1, 15.0, 13.0]).regressed);
        // Reliable, but only 20% slower.
        let small = compare_metric(
            "scroll",
            &[5.0; 5],
            &[6.0, 6.1, 6.0, 6.2, 6.0],
            DEFAULT_MAX_SLOWDOWN_PCT,
        );
        assert!(small.p_value < 0.01 && !small.regressed);
        // Twice as slow, but 0.02 ms.
        let tiny = compare_metric("switch", &[0.02; 5], &[0.04; 5], DEFAULT_MAX_SLOWDOWN_PCT);
        assert!(tiny.p_value < 0.01 && !tiny.regressed);
    }

    #[test]
    fn p_values_match_the_exact_mann_whitney_distribution() {
        let low = [1.0, 2.0, 3.0, 4.0, 5.0];
        let high = [6.0, 7.0, 8.0, 9.0, 10.0];
        assert!((slower_by_chance(&low, &high) - 1.0 / 252.0).abs() < 1e-12);
        assert!((slower_by_chance(&high, &low) - 1.0).abs() < 1e-12);
        let one_swap = [4.5, 7.0, 8.0, 9.0, 10.0];
        assert!((slower_by_chance(&low, &one_swap) - 2.0 / 252.0).abs() < 1e-12);
        assert!((slower_by_chance(&low, &low) - 1.0).abs() > 0.1);
    }

    #[test]
    fn only_metrics_of_every_run_are_compared() {
        let run = |metrics: &[(&str, f64)]| LatencySamples {
            workload_revision: WORKLOAD_REVISION,
            p50_ms: metrics
                .iter()
                .map(|&(name, value)| (name.to_owned(), value))
                .collect(),
        };
        let compared = compare_runs(
            &[run(&[("a", 1.0), ("removed", 1.0)])],
            &[run(&[("a", 1.0), ("added", 1.0)])],
            DEFAULT_MAX_SLOWDOWN_PCT,
        );
        let names: Vec<&str> = compared.iter().map(|c| c.metric.as_str()).collect();
        assert_eq!(names, ["a"]);
    }
}
