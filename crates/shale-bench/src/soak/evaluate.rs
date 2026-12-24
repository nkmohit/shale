//! Memory and file samples, their trend, and the comparison with the limits.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use shale_store::Store;
use shale_ui::ShaleUiState;

use crate::budgets::SOAK_MAX_UI_CITATIONS;
use crate::hardware::{current_process_rss_bytes, read_self_pss_kb};

use super::{MIB, SoakBudgetEvaluation, SoakConfig, SoakSample};

/// When a sample is taken, and the files it measures.
pub(super) struct SampleParams<'a> {
    pub(super) cycle: usize,
    pub(super) elapsed: Duration,
    pub(super) db_path: &'a Path,
    pub(super) wal_path: &'a Path,
    pub(super) peak_wal_since_prev_bytes: u64,
    pub(super) is_warmup_anchor: bool,
}

pub(super) fn capture_sample(
    store: &Store,
    ui_state: &ShaleUiState,
    params: SampleParams<'_>,
) -> Result<SoakSample> {
    let SampleParams {
        cycle,
        elapsed,
        db_path,
        wal_path,
        peak_wal_since_prev_bytes,
        is_warmup_anchor,
    } = params;
    let rss_bytes = current_process_rss_bytes().unwrap_or(0);
    let pss_kb = read_self_pss_kb();
    let db_bytes = required_file_len(db_path)?;
    let wal_bytes = optional_file_len(wal_path)?;
    let stored_conversations = store.list_conversations()?.len();
    let stored_messages = store.count_messages()?;
    let ui_citations_cached = ui_state.message_citations.len();

    Ok(SoakSample {
        cycle,
        elapsed_ms: elapsed.as_secs_f64() * 1_000.0,
        rss_bytes,
        rss_mib: bytes_to_mib(rss_bytes),
        pss_kb,
        db_bytes,
        wal_bytes,
        peak_wal_since_prev_bytes: peak_wal_since_prev_bytes.max(wal_bytes),
        stored_conversations,
        stored_messages,
        ui_citations_cached,
        is_warmup_anchor,
    })
}

/// The results of a soak run that have a limit.
pub(super) struct SoakMeasurements {
    pub(super) rss_growth_mib: f64,
    pub(super) rss_growth_pct: f64,
    pub(super) peak_wal_mib: f64,
    pub(super) final_wal_mib: f64,
    pub(super) dropped_tokens: usize,
    pub(super) missed_cancellations: usize,
    pub(super) final_ui_citations_cached: usize,
}

pub(super) fn evaluate_soak_budgets(
    config: &SoakConfig,
    measured: SoakMeasurements,
) -> SoakBudgetEvaluation {
    let SoakMeasurements {
        rss_growth_mib,
        rss_growth_pct,
        peak_wal_mib,
        final_wal_mib,
        dropped_tokens,
        missed_cancellations,
        final_ui_citations_cached,
    } = measured;
    let rss_growth_within_mib_budget = rss_growth_mib <= config.max_rss_growth_mib;
    let rss_growth_within_pct_budget = rss_growth_pct <= config.max_rss_growth_pct;
    let rss_within_budget = rss_growth_within_mib_budget && rss_growth_within_pct_budget;
    let wal_within_budget =
        peak_wal_mib <= config.max_wal_mib && final_wal_mib <= config.max_wal_mib;
    let zero_dropped_tokens = dropped_tokens == 0;
    let cancellations_honored = missed_cancellations == 0;
    let caches_bounded = final_ui_citations_cached <= SOAK_MAX_UI_CITATIONS;

    let mut failure_reasons = Vec::new();
    if !rss_within_budget {
        failure_reasons.push(format!(
            "post-warmup RSS grew by {rss_growth_mib:+.2} MiB ({rss_growth_pct:+.1}%), exceeding budget (<= {:.2} MiB and <= {:.1}%)",
            config.max_rss_growth_mib, config.max_rss_growth_pct
        ));
    }
    if !wal_within_budget {
        failure_reasons.push(format!(
            "SQLite WAL size exceeded budget <= {:.2} MiB (peak={peak_wal_mib:.2} MiB, final={final_wal_mib:.2} MiB)",
            config.max_wal_mib
        ));
    }
    if !zero_dropped_tokens {
        failure_reasons.push(format!(
            "detected {dropped_tokens} dropped or mismatched tokens across completed SSE/Arena streams"
        ));
    }
    if !cancellations_honored {
        failure_reasons.push(format!(
            "detected {missed_cancellations} required cancellation stream(s)/column(s) that did not terminate as cancelled"
        ));
    }
    if !caches_bounded {
        failure_reasons.push(format!(
            "ShaleUiState::message_citations grew to {final_ui_citations_cached} entries (cap <= {SOAK_MAX_UI_CITATIONS})"
        ));
    }

    let passed = failure_reasons.is_empty();
    SoakBudgetEvaluation {
        rss_growth_within_mib_budget,
        rss_growth_within_pct_budget,
        rss_within_budget,
        wal_within_budget,
        zero_dropped_tokens,
        cancellations_honored,
        caches_bounded,
        passed,
        failure_reasons,
    }
}

/// Computes ordinary least squares slope (`dy/dx`) over `(x, y)` points.
/// Returns `0.0` when fewer than 2 distinct `x` values are present.
#[must_use]
pub fn linear_regression_slope(points: &[(f64, f64)]) -> f64 {
    if points.len() < 2 {
        return 0.0;
    }
    let n = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_y = points.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in points {
        let dx = x - mean_x;
        num += dx * (y - mean_y);
        den += dx * dx;
    }
    if den.abs() <= f64::EPSILON {
        0.0
    } else {
        num / den
    }
}

pub(super) fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Reads the byte length of a file that is expected to exist (such as the main SQLite DB).
pub(super) fn required_file_len(path: &Path) -> Result<u64> {
    let meta = fs::metadata(path)
        .with_context(|| format!("failed to read file metadata for {}", path.display()))?;
    Ok(meta.len())
}

/// Reads the byte length of an optional sidecar file (such as SQLite `-wal`).
///
/// Missing files (`ErrorKind::NotFound`) are expected after a `TRUNCATE` checkpoint and
/// return `Ok(0)`. Permission errors and other metadata I/O failures are surfaced with the
/// offending path and underlying OS error so measurement failures never look like a healthy zero.
pub(super) fn optional_file_len(path: &Path) -> Result<u64> {
    optional_file_len_with(path, |p| fs::metadata(p).map(|m| m.len()))
}

pub(super) fn optional_file_len_with<F>(path: &Path, stat_len: F) -> Result<u64>
where
    F: FnOnce(&Path) -> std::io::Result<u64>,
{
    match stat_len(path) {
        Ok(len) => Ok(len),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(anyhow::Error::new(err))
            .with_context(|| format!("failed to read file metadata for {}", path.display())),
    }
}

pub(crate) fn bytes_to_mib(bytes: u64) -> f64 {
    (bytes as f64) / MIB
}
