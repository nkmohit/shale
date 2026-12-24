//! Percentile statistics and CSV formatting utilities for benchmark reporting.

use serde::{Deserialize, Serialize};

/// Aggregated distribution summary across benchmark iterations.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SummaryStats {
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
}

impl SummaryStats {
    /// Computes [`SummaryStats`] from raw sample measurements.
    ///
    /// Non-finite values (`NaN`, `±inf`) are filtered out. Returns an all-zero
    /// summary when no finite samples are provided.
    #[must_use]
    pub fn from_samples(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return Self {
                count: 0,
                min: 0.0,
                p50: 0.0,
                p95: 0.0,
                p99: 0.0,
                max: 0.0,
                mean: 0.0,
            };
        }

        sorted.sort_by(f64::total_cmp);
        let count = sorted.len();
        let min = sorted[0];
        let max = sorted[count - 1];
        let sum: f64 = sorted.iter().sum();
        let mean = sum / (count as f64);

        Self {
            count,
            min,
            p50: percentile_sorted(&sorted, 0.50),
            p95: percentile_sorted(&sorted, 0.95),
            p99: percentile_sorted(&sorted, 0.99),
            max,
            mean,
        }
    }

    /// Constructs a single-observation summary where every percentile equals `value`.
    #[must_use]
    pub fn single(value: f64) -> Self {
        let clean = if value.is_finite() { value } else { 0.0 };
        Self {
            count: 1,
            min: clean,
            p50: clean,
            p95: clean,
            p99: clean,
            max: clean,
            mean: clean,
        }
    }
}

/// Computes a linear-interpolated percentile (`q` in `0.0..=1.0`) over a non-empty sorted slice.
#[must_use]
pub fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let clamped = q.clamp(0.0, 1.0);
    let pos = clamped * ((sorted.len() - 1) as f64);
    let lower = pos.floor() as usize;
    let upper = pos.ceil() as usize;
    if lower == upper {
        sorted[lower]
    } else {
        let weight = pos - (lower as f64);
        sorted[lower] * (1.0 - weight) + sorted[upper] * weight
    }
}

/// Returns the smallest value of each position over several passes of the same work.
///
/// Returns `None` when there is no pass or the passes have different lengths.
#[must_use]
pub fn fastest_per_sample(passes: &[Vec<f64>]) -> Option<Vec<f64>> {
    let (first, rest) = passes.split_first()?;
    let mut fastest = first.clone();
    for pass in rest {
        if pass.len() != fastest.len() {
            return None;
        }
        for (best, &sample) in fastest.iter_mut().zip(pass) {
            *best = best.min(sample);
        }
    }
    Some(fastest)
}

/// Escapes a field value according to RFC 4180 CSV rules.
#[must_use]
pub fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        let escaped = field.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        field.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_stats_computes_exact_median_and_percentiles() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        let stats = SummaryStats::from_samples(&values);
        assert_eq!(stats.count, 100);
        assert!((stats.min - 1.0).abs() < 1e-9);
        assert!((stats.max - 100.0).abs() < 1e-9);
        assert!((stats.p50 - 50.5).abs() < 1e-9);
        assert!((stats.p95 - 95.05).abs() < 1e-9);
        assert!((stats.p99 - 99.01).abs() < 1e-9);
        assert!((stats.mean - 50.5).abs() < 1e-9);
    }

    #[test]
    fn summary_stats_handles_empty_and_single_inputs() {
        let empty = SummaryStats::from_samples(&[]);
        assert_eq!(empty.count, 0);
        assert_eq!(empty.p50, 0.0);

        let single = SummaryStats::from_samples(&[42.25]);
        assert_eq!(single.count, 1);
        assert!((single.p50 - 42.25).abs() < 1e-9);
        assert!((single.p99 - 42.25).abs() < 1e-9);
    }

    #[test]
    fn fastest_per_sample_drops_noise_but_keeps_work_that_is_always_slow() {
        let passes = [vec![1.0, 9.0, 50.0], vec![40.0, 8.0, 1.5]];
        assert_eq!(fastest_per_sample(&passes), Some(vec![1.0, 8.0, 1.5]));
        assert_eq!(fastest_per_sample(&[vec![1.0], vec![]]), None);
        assert_eq!(fastest_per_sample(&[]), None);
    }

    #[test]
    fn csv_escape_quotes_commas_quotes_and_newlines() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
    }
}
