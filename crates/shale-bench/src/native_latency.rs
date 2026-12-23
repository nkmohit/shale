//! Reproducible native-window keystroke-to-present and 10k-message scroll
//! frame-presentation benchmark harness (`shale-bench native-latency`, `#362`).
//!
//! Automates the exact workflow from GitHub Issue #362:
//! 1. Seeds a fresh isolated SQLite database (default: 10,000 messages in a single
//!    10,000-message conversation, or reuses `--db <PATH>`).
//! 2. Launches the `shale` binary with isolated profile directories, `SHALE_BENCH_READY_FILE`,
//!    `SHALE_BENCH_LATENCY_OUT`, and `SHALE_BENCH_LATENCY_CONFIG`.
//! 3. Collects the single-clock-domain (`std::time::Instant`) [`NativeLatencyCapture`] JSON
//!    written by the app's opt-in [`shale_ui::NativeLatencyProbe`]:
//!    - Keystroke-to-paint and keystroke-to-present latency (default 20 single-character inputs)
//!    - Discrete one-page scroll latency (default 30 one-page inputs, measured separately)
//!    - Uninterrupted continuous scroll frame intervals (default 120 consecutive active frames,
//!      strictly excluding idle gaps, with explicit active-stall identification)
//!    - CPU-only dispatch and frame paint timings kept strictly separate from presentation timings
//! 4. Evaluates hardware desktop budgets (`Keystroke p95 < 10.0 ms`, `Continuous scroll p50 < 8.3 ms`
//!    and `p95 < 12.0 ms`, exact character order, 100% input correlation, and active stall counts)
//!    and emits structured JSON and Markdown reports.
//!
//! The verdict is `PASS`, `FAIL` or `INCOMPLETE` ([`NativeLatencyVerdict`]). A run is
//! `INCOMPLETE` when it cannot prove either: input bypassed GPUI dispatch, the thread did not
//! scroll, or the display refreshes too slowly (or at an unknown rate) to show the target.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shale_ui::{
    KEYSTROKE_DISPATCH_NATIVE, NativeLatencyBenchConfig, NativeLatencyCapture, NativeLatencySample,
    SCROLL_DISPATCH_NATIVE, dropped_frame_threshold_ms,
};
use tempfile::TempDir;

use crate::budgets::DesktopBudgets;
use crate::compare::copy_sqlite_with_sidecars;
use crate::hardware::{
    HardwareInfo, has_display_server, is_software_rasterizer_env, terminate_process_tree,
};
use crate::runner::resolve_release_binary_path;
use crate::seed::{DEFAULT_SEED, SeedConfig, seed_sqlite_database};
use crate::stats::SummaryStats;

/// Environment variable consumed by `shale` to write the native latency capture JSON.
pub const SHALE_BENCH_LATENCY_OUT_ENV: &str = "SHALE_BENCH_LATENCY_OUT";

/// Environment variable consumed by `shale` to configure the opt-in native latency probe.
pub const SHALE_BENCH_LATENCY_CONFIG_ENV: &str = "SHALE_BENCH_LATENCY_CONFIG";

/// Environment variable consumed by `shale` to signal first-frame readiness.
pub const SHALE_BENCH_READY_FILE_ENV: &str = "SHALE_BENCH_READY_FILE";

/// Default timeout in ms waiting for a native latency benchmark run to complete.
pub const DEFAULT_NATIVE_LATENCY_TIMEOUT_MS: u64 = 60_000;

/// Relative timer tolerance on the continuous-scroll median, see [`scroll_p50_limit_ms`].
const SCROLL_P50_TOLERANCE: f64 = 0.02;

/// Highest median frame interval accepted as meeting `budget_ms`.
///
/// The documented 8.3 ms budget is 120 FPS rounded down, while a perfect 120 Hz display
/// delivers a frame every 8.333 ms. The limit is therefore the exact interval of the frame
/// rate that the budget stands for, plus 2% for timer jitter (8.5 ms for 120 FPS).
#[must_use]
pub fn scroll_p50_limit_ms(budget_ms: f64) -> f64 {
    let target_fps = (1_000.0 / budget_ms).floor().max(1.0);
    1_000.0 / target_fps * (1.0 + SCROLL_P50_TOLERANCE)
}

/// Configuration for [`run_native_latency_benchmark`] (`shale-bench native-latency`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeLatencyHarnessConfig {
    /// Optional explicit path to the `shale` binary (otherwise resolves release binary).
    pub binary_path: Option<PathBuf>,
    /// Optional existing SQLite database to open instead of seeding a fresh thread.
    pub db_path: Option<PathBuf>,
    /// Deterministic PRNG seed used when seeding a fresh SQLite database.
    pub seed: u64,
    /// Total seeded messages when `db_path` is `None`. Default: `10,000` (matching #362).
    pub messages: usize,
    /// Messages per conversation when `db_path` is `None`. Default: `10,000` (single 10k thread).
    pub per_chat: usize,
    /// In-window instrumentation workload configuration passed via `SHALE_BENCH_LATENCY_CONFIG`.
    pub probe: NativeLatencyBenchConfig,
    /// Maximum wall-clock wait in ms before terminating the child process. Default: `60,000`.
    pub timeout_ms: u64,
    /// Hardware desktop budgets against which native presentation metrics are evaluated.
    pub desktop_budgets: DesktopBudgets,
    /// Optional extra CLI flags forwarded to the target binary.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Default for NativeLatencyHarnessConfig {
    fn default() -> Self {
        let probe = NativeLatencyBenchConfig {
            min_messages: 10_000,
            ..NativeLatencyBenchConfig::default()
        };
        Self {
            binary_path: None,
            db_path: None,
            seed: DEFAULT_SEED,
            messages: 10_000,
            per_chat: 10_000,
            probe,
            timeout_ms: DEFAULT_NATIVE_LATENCY_TIMEOUT_MS,
            desktop_budgets: DesktopBudgets::default(),
            extra_args: Vec::new(),
        }
    }
}

impl NativeLatencyHarnessConfig {
    /// Validates configuration invariants before launching the target binary.
    pub fn validate(&self) -> Result<()> {
        if self.db_path.is_none() && self.messages == 0 {
            bail!("native-latency `--messages` must be >= 1");
        }
        if self.db_path.is_none() && self.per_chat == 0 {
            bail!("native-latency `--per-chat` must be >= 1");
        }
        if self.timeout_ms < 1_000 {
            bail!(
                "native-latency `--timeout-ms` must be >= 1000 ms, got {}",
                self.timeout_ms
            );
        }
        Ok(())
    }
}

/// Aggregated statistics separating native presentation timings from CPU-only timings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencyMetrics {
    /// Correlated keystroke receipt -> its frame submitted by `present()` (ms).
    pub keystroke_input_to_present_ms: Option<SummaryStats>,
    /// The same latency without the wait for the display's refresh tick (ms).
    pub keystroke_app_latency_ms: Option<SummaryStats>,
    /// Wait for the display's refresh tick contained in the input-to-present latency (ms).
    pub keystroke_display_wait_ms: Option<SummaryStats>,
    /// Correlated keystroke receipt -> first correlated frame paint commit before GPU present (ms).
    pub keystroke_input_to_paint_ms: Option<SummaryStats>,
    /// CPU-only GPUI render + layout + paint duration of correlated keystroke frames (ms).
    pub keystroke_frame_cpu_ms: Option<SummaryStats>,
    /// CPU-only synchronous keystroke dispatch duration (ms).
    pub keystroke_cpu_dispatch_ms: Option<SummaryStats>,
    pub keystroke_correlated: usize,
    pub keystroke_total: usize,
    pub keystroke_skipped_unrelated_frames: usize,

    /// Correlated discrete one-page scroll receipt -> its frame submitted by `present()` (ms).
    pub discrete_scroll_input_to_present_ms: Option<SummaryStats>,
    /// The same latency without the wait for the display's refresh tick (ms).
    pub discrete_scroll_app_latency_ms: Option<SummaryStats>,
    /// Correlated discrete one-page scroll receipt -> first correlated paint commit (ms).
    pub discrete_scroll_input_to_paint_ms: Option<SummaryStats>,
    /// CPU-only GPUI render + layout + paint duration of correlated discrete scroll frames (ms).
    pub discrete_scroll_frame_cpu_ms: Option<SummaryStats>,
    /// CPU-only synchronous discrete scroll dispatch duration (ms).
    pub discrete_scroll_cpu_dispatch_ms: Option<SummaryStats>,
    pub discrete_scroll_correlated: usize,
    pub discrete_scroll_total: usize,
    pub discrete_scroll_skipped_unrelated_frames: usize,

    /// Consecutive actively-driven continuous-scroll frame presentation intervals (ms; zero idle gaps).
    pub continuous_scroll_frame_interval_ms: Option<SummaryStats>,
    /// CPU-only GPUI render + layout + paint duration per continuous-scroll frame (ms).
    pub continuous_scroll_frame_cpu_ms: Option<SummaryStats>,
    /// Effective median presentation rate (`1000.0 / p50`) during uninterrupted continuous scroll.
    pub continuous_scroll_effective_fps_p50: Option<f64>,
    /// Active frame intervals exceeding `capture.continuous_scroll.stall_threshold_ms`.
    pub continuous_scroll_stalls_over_threshold: usize,
    /// Estimated dropped frames (`interval_ms > dropped_frame_threshold_ms`).
    pub continuous_scroll_estimated_dropped_frames: usize,
    /// Number of continuous-scroll frames that visibly moved `logical_scroll_top`.
    pub continuous_scroll_position_changes: usize,
}

/// Outcome of comparing a native capture, or one metric of it, with its hardware target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeLatencyVerdict {
    /// Measured through the native path and within the target.
    Pass,
    /// Measured and outside the target.
    Fail,
    /// The run cannot prove whether the target is met.
    Incomplete,
}

impl NativeLatencyVerdict {
    fn from_findings(failed: bool, incomplete: bool) -> Self {
        if failed {
            Self::Fail
        } else if incomplete {
            Self::Incomplete
        } else {
            Self::Pass
        }
    }

    /// Upper-case label used in reports.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Incomplete => "INCOMPLETE",
        }
    }
}

/// Evaluation of native presentation timings against [`DesktopBudgets`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencyBudgetEvaluation {
    pub keystroke_p95_budget_ms: f64,
    pub scroll_p50_budget_ms: f64,
    /// Limit applied to the measured median, see [`scroll_p50_limit_ms`].
    pub scroll_p50_limit_ms: f64,
    pub scroll_p95_budget_ms: f64,
    pub keystroke_present_within_budget: bool,
    pub keystroke_ordered: bool,
    pub keystroke_all_correlated: bool,
    pub discrete_scroll_all_correlated: bool,
    pub continuous_scroll_p50_within_budget: bool,
    pub continuous_scroll_p95_within_budget: bool,
    pub continuous_scroll_zero_active_stalls: bool,
    pub keystroke_verdict: NativeLatencyVerdict,
    pub continuous_scroll_verdict: NativeLatencyVerdict,
    pub verdict: NativeLatencyVerdict,
    /// `true` only for [`NativeLatencyVerdict::Pass`].
    pub passed: bool,
    pub failure_reasons: Vec<String>,
    /// Why the run cannot prove that the targets are met.
    pub incomplete_reasons: Vec<String>,
}

/// Full native-window latency & 10k-scroll presentation report produced by `shale-bench native-latency`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencyReport {
    pub hardware: HardwareInfo,
    pub software_rasterizer: bool,
    pub binary_path: String,
    pub seed: u64,
    pub cold_start_first_frame_ms: Option<f64>,
    pub metrics: NativeLatencyMetrics,
    pub evaluation: NativeLatencyBudgetEvaluation,
    pub desktop_budgets: DesktopBudgets,
    pub capture: NativeLatencyCapture,
}

fn summary_from_slice(samples: &[f64]) -> Option<SummaryStats> {
    if samples.is_empty() {
        None
    } else {
        Some(SummaryStats::from_samples(samples))
    }
}

fn correlated_metric_stats(
    samples: &[NativeLatencySample],
    extract: impl Fn(&NativeLatencySample) -> f64,
) -> Option<SummaryStats> {
    let vals: Vec<f64> = samples
        .iter()
        .filter(|s| s.correlated)
        .map(extract)
        .filter(|v| v.is_finite())
        .collect();
    summary_from_slice(&vals)
}

/// Evaluates a raw [`NativeLatencyCapture`] against hardware desktop budgets and computes
/// separated presentation vs CPU-only percentile summaries.
#[must_use]
pub fn evaluate_native_latency_capture(
    capture: NativeLatencyCapture,
    hardware: HardwareInfo,
    binary_path: String,
    seed: u64,
    cold_start_first_frame_ms: Option<f64>,
    desktop_budgets: DesktopBudgets,
) -> NativeLatencyReport {
    let software_rasterizer = is_software_rasterizer_env(&hardware.gpu_and_display);

    let keystroke_total = capture.keystroke_samples.len();
    let keystroke_correlated = capture
        .keystroke_samples
        .iter()
        .filter(|s| s.correlated)
        .count();
    let keystroke_skipped_unrelated_frames: usize = capture
        .keystroke_samples
        .iter()
        .map(|s| s.skipped_unrelated_frames)
        .sum();
    let keystroke_input_to_present_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.input_to_present_ms);
    let keystroke_app_latency_ms = correlated_metric_stats(
        &capture.keystroke_samples,
        NativeLatencySample::app_latency_ms,
    );
    let keystroke_display_wait_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.display_wait_ms);
    let keystroke_input_to_paint_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.input_to_paint_ms);
    let keystroke_frame_cpu_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.frame_cpu_ms);
    let keystroke_cpu_dispatch_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.cpu_dispatch_ms);

    let discrete_scroll_total = capture.discrete_scroll_samples.len();
    let discrete_scroll_correlated = capture
        .discrete_scroll_samples
        .iter()
        .filter(|s| s.correlated)
        .count();
    let discrete_scroll_skipped_unrelated_frames: usize = capture
        .discrete_scroll_samples
        .iter()
        .map(|s| s.skipped_unrelated_frames)
        .sum();
    let discrete_scroll_input_to_present_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.input_to_present_ms);
    let discrete_scroll_app_latency_ms = correlated_metric_stats(
        &capture.discrete_scroll_samples,
        NativeLatencySample::app_latency_ms,
    );
    let discrete_scroll_input_to_paint_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.input_to_paint_ms);
    let discrete_scroll_frame_cpu_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.frame_cpu_ms);
    let discrete_scroll_cpu_dispatch_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.cpu_dispatch_ms);

    let continuous_scroll_frame_interval_ms =
        summary_from_slice(&capture.continuous_scroll.frame_intervals_ms);
    let continuous_scroll_frame_cpu_ms =
        summary_from_slice(&capture.continuous_scroll.frame_cpu_ms);
    let continuous_scroll_effective_fps_p50 = continuous_scroll_frame_interval_ms
        .filter(|s| s.p50.is_finite() && s.p50 > 0.0)
        .map(|s| 1_000.0 / s.p50);

    let metrics = NativeLatencyMetrics {
        keystroke_input_to_present_ms,
        keystroke_app_latency_ms,
        keystroke_display_wait_ms,
        keystroke_input_to_paint_ms,
        keystroke_frame_cpu_ms,
        keystroke_cpu_dispatch_ms,
        keystroke_correlated,
        keystroke_total,
        keystroke_skipped_unrelated_frames,
        discrete_scroll_input_to_present_ms,
        discrete_scroll_app_latency_ms,
        discrete_scroll_input_to_paint_ms,
        discrete_scroll_frame_cpu_ms,
        discrete_scroll_cpu_dispatch_ms,
        discrete_scroll_correlated,
        discrete_scroll_total,
        discrete_scroll_skipped_unrelated_frames,
        continuous_scroll_frame_interval_ms,
        continuous_scroll_frame_cpu_ms,
        continuous_scroll_effective_fps_p50,
        continuous_scroll_stalls_over_threshold: capture.continuous_scroll.stalls_over_threshold,
        continuous_scroll_estimated_dropped_frames: capture
            .continuous_scroll
            .estimated_dropped_frames,
        continuous_scroll_position_changes: capture.continuous_scroll.scroll_position_changes,
    };

    let refresh_interval_ms = capture
        .display_refresh_interval_ms
        .filter(|ms| ms.is_finite() && *ms > 0.0);

    // Keystrokes.
    let mut failure_reasons = Vec::new();
    let mut incomplete_reasons = Vec::new();
    let keystroke_ordered = capture.characters_in_order;
    if !keystroke_ordered {
        failure_reasons.push(format!(
            "typed characters out of order (expected {:?}, observed {:?})",
            capture.expected_typed_text, capture.observed_typed_text
        ));
    }

    let keystroke_all_correlated = keystroke_total > 0 && keystroke_correlated == keystroke_total;
    if !keystroke_all_correlated {
        failure_reasons.push(format!(
            "only {keystroke_correlated}/{keystroke_total} keystrokes correlated with presented frames"
        ));
    }

    // The fallback writes the expected text itself, so order and correlation prove nothing.
    if capture.keystroke_dispatch_mode != KEYSTROKE_DISPATCH_NATIVE {
        incomplete_reasons.push(format!(
            "keystrokes did not reach the composer through GPUI input dispatch (mode `{}`)",
            capture.keystroke_dispatch_mode
        ));
    }
    if capture.config.discrete_input_gap_ms == 0 {
        incomplete_reasons.push(
            "inputs were dispatched on the display tick itself (`discrete_input_gap_ms` is 0), so the refresh wait was not sampled"
                .to_owned(),
        );
    }

    let keystroke_p95_budget_ms = desktop_budgets.keystroke_to_glyph_p95_ms;
    let keystroke_present_within_budget = keystroke_input_to_present_ms
        .is_some_and(|s| s.p95.is_finite() && s.p95 <= keystroke_p95_budget_ms);
    if !keystroke_present_within_budget {
        match (keystroke_input_to_present_ms, keystroke_app_latency_ms) {
            (Some(present), Some(app)) => {
                let miss = format!(
                    "keystroke-to-present p95 {:.2} ms exceeded {keystroke_p95_budget_ms:.1} ms hardware target (p50 {:.2} ms, p95 without the display refresh wait {:.2} ms)",
                    present.p95, present.p50, app.p95
                );
                match refresh_interval_ms {
                    None => incomplete_reasons.push(format!(
                        "{miss}; the display refresh interval is unknown, so its share cannot be separated"
                    )),
                    // Input arrives at any point of the refresh cycle, so the p95 wait alone
                    // is 95% of an interval. Where that exceeds the target (60 Hz), no app
                    // could meet it, and only the app's own share can be judged.
                    Some(interval_ms)
                        if interval_ms * 0.95 > keystroke_p95_budget_ms
                            && app.p95 <= keystroke_p95_budget_ms =>
                    {
                        incomplete_reasons.push(format!(
                            "{miss}; a {:.0} Hz display cannot show the target, measure on 120 Hz or faster",
                            1_000.0 / interval_ms
                        ));
                    }
                    Some(_) => failure_reasons.push(miss),
                }
            }
            _ => failure_reasons
                .push("no correlated keystroke-to-present samples captured".to_owned()),
        }
    }
    let keystroke_verdict = NativeLatencyVerdict::from_findings(
        !failure_reasons.is_empty(),
        !incomplete_reasons.is_empty(),
    );

    let discrete_scroll_all_correlated =
        discrete_scroll_total > 0 && discrete_scroll_correlated == discrete_scroll_total;
    if !discrete_scroll_all_correlated {
        failure_reasons.push(format!(
            "only {discrete_scroll_correlated}/{discrete_scroll_total} discrete one-page scrolls correlated with presented frames"
        ));
    }

    // Continuous scroll.
    let mut scroll_failures = Vec::new();
    let mut scroll_incomplete = Vec::new();
    if capture.scroll_dispatch_mode != SCROLL_DISPATCH_NATIVE {
        scroll_incomplete.push(format!(
            "scrolling did not go through GPUI wheel events (mode `{}`)",
            capture.scroll_dispatch_mode
        ));
    }
    // Every driven frame scrolls, so a burst that mostly stood still timed idle frames.
    let frames_driven = capture.continuous_scroll.frames_driven;
    let position_changes = capture.continuous_scroll.scroll_position_changes;
    if position_changes == 0 || position_changes * 2 < frames_driven {
        scroll_incomplete.push(format!(
            "continuous scroll moved the thread in only {position_changes} of {frames_driven} frames"
        ));
    }

    let scroll_p50_budget_ms = desktop_budgets.scroll_frame_p50_ms;
    let scroll_p50_limit_ms = scroll_p50_limit_ms(scroll_p50_budget_ms);
    let scroll_p95_budget_ms = desktop_budgets.scroll_frame_p95_ms;
    let continuous_scroll_p50_within_budget = continuous_scroll_frame_interval_ms
        .is_some_and(|s| s.p50.is_finite() && s.p50 <= scroll_p50_limit_ms);
    let continuous_scroll_p95_within_budget = continuous_scroll_frame_interval_ms
        .is_some_and(|s| s.p95.is_finite() && s.p95 <= scroll_p95_budget_ms);
    let continuous_scroll_zero_active_stalls = capture.continuous_scroll.stalls_over_threshold == 0;

    if let Some(s) = continuous_scroll_frame_interval_ms {
        let mut scroll_misses = Vec::new();
        if !continuous_scroll_p50_within_budget {
            scroll_misses.push(format!(
                "continuous scroll p50 {:.2} ms exceeded {scroll_p50_budget_ms:.1} ms hardware target (limit {scroll_p50_limit_ms:.2} ms)",
                s.p50
            ));
        }
        if !continuous_scroll_p95_within_budget {
            scroll_misses.push(format!(
                "continuous scroll p95 {:.2} ms exceeded {scroll_p95_budget_ms:.1} ms hardware target",
                s.p95
            ));
        }
        if !continuous_scroll_zero_active_stalls {
            scroll_misses.push(format!(
                "detected {} active continuous-scroll stall(s) > {:.1} ms (max {:.2} ms)",
                capture.continuous_scroll.stalls_over_threshold,
                capture.continuous_scroll.stall_threshold_ms,
                s.max
            ));
        }
        // A display slower than the target paces even a perfect app over it. That leaves the
        // target unproven as long as the app kept up with the display.
        let display_explains_misses = match refresh_interval_ms {
            None => true,
            Some(interval_ms) => {
                interval_ms > scroll_p50_limit_ms
                    && s.p95 <= dropped_frame_threshold_ms(refresh_interval_ms)
                    && continuous_scroll_zero_active_stalls
            }
        };
        if display_explains_misses {
            let display = refresh_interval_ms.map_or_else(
                || "the display refresh interval is unknown".to_owned(),
                |ms| format!("the display refreshes at only {:.0} Hz", 1_000.0 / ms),
            );
            scroll_incomplete.extend(
                scroll_misses
                    .into_iter()
                    .map(|miss| format!("{miss}; {display}")),
            );
        } else {
            scroll_failures.extend(scroll_misses);
        }
    } else {
        scroll_failures.push("no continuous scroll frame intervals captured".to_owned());
    }
    let continuous_scroll_verdict = NativeLatencyVerdict::from_findings(
        !scroll_failures.is_empty(),
        !scroll_incomplete.is_empty(),
    );
    failure_reasons.extend(scroll_failures);
    incomplete_reasons.extend(scroll_incomplete);

    let verdict = NativeLatencyVerdict::from_findings(
        !failure_reasons.is_empty(),
        !incomplete_reasons.is_empty(),
    );
    let passed = verdict == NativeLatencyVerdict::Pass;

    NativeLatencyReport {
        hardware,
        software_rasterizer,
        binary_path,
        seed,
        cold_start_first_frame_ms,
        metrics,
        evaluation: NativeLatencyBudgetEvaluation {
            keystroke_p95_budget_ms,
            scroll_p50_budget_ms,
            scroll_p50_limit_ms,
            scroll_p95_budget_ms,
            keystroke_present_within_budget,
            keystroke_ordered,
            keystroke_all_correlated,
            discrete_scroll_all_correlated,
            continuous_scroll_p50_within_budget,
            continuous_scroll_p95_within_budget,
            continuous_scroll_zero_active_stalls,
            keystroke_verdict,
            continuous_scroll_verdict,
            verdict,
            passed,
            failure_reasons,
            incomplete_reasons,
        },
        desktop_budgets,
        capture,
    }
}

/// Seeds conversations without side branches. The probe waits for `min_messages` on the active
/// path, and a branched conversation keeps a quarter of its messages off that path.
fn native_latency_seed_config(config: &NativeLatencyHarnessConfig) -> SeedConfig {
    SeedConfig {
        branch_conversation_pct: 0,
        ..SeedConfig::custom(config.seed, config.messages, config.per_chat)
    }
}

/// Puts the benchmark database into the isolated profile: a copy of `--db`, or a fresh seed.
fn stage_database(config: &NativeLatencyHarnessConfig, data_dir: &Path) -> Result<PathBuf> {
    if let Some(existing) = &config.db_path {
        if !existing.is_file() {
            bail!(
                "specified --db file '{}' does not exist",
                existing.display()
            );
        }
        // Copy existing DB into isolated profile so benchmark never mutates caller's DB.
        let staged = data_dir.join("scroll.db");
        // Its WAL may hold recent messages that were never checkpointed into the main file.
        copy_sqlite_with_sidecars(existing, &staged)?;
        Ok(staged)
    } else {
        let seeded_path = data_dir.join("scroll.db");
        let seed_cfg = native_latency_seed_config(config);
        let _ = seed_sqlite_database(seed_cfg, &seeded_path)?;
        Ok(seeded_path)
    }
}

/// Loads a previously written [`NativeLatencyCapture`] JSON file and evaluates it into a full
/// [`NativeLatencyReport`].
pub fn load_and_evaluate_capture_file(
    capture_path: &Path,
    desktop_budgets: DesktopBudgets,
) -> Result<NativeLatencyReport> {
    let raw = fs::read_to_string(capture_path).with_context(|| {
        format!(
            "failed reading native latency capture JSON '{}'",
            capture_path.display()
        )
    })?;
    let capture: NativeLatencyCapture = serde_json::from_str(&raw).with_context(|| {
        format!(
            "failed parsing native latency capture JSON '{}'",
            capture_path.display()
        )
    })?;
    let hardware = HardwareInfo::detect();
    Ok(evaluate_native_latency_capture(
        capture,
        hardware,
        capture_path.display().to_string(),
        DEFAULT_SEED,
        None,
        desktop_budgets,
    ))
}

/// Runs the native-window keystroke-to-present and 10k-message scroll benchmark against the
/// resolved `shale` desktop binary, requiring an active desktop display server (or Xvfb).
pub fn run_native_latency_benchmark(
    config: &NativeLatencyHarnessConfig,
) -> Result<NativeLatencyReport> {
    config.validate()?;

    if !has_display_server() {
        bail!(
            "no DISPLAY/WAYLAND_DISPLAY available for `shale-bench native-latency`; run on a native desktop session (Metal/Vulkan/DirectX) or under `xvfb-run -a`"
        );
    }

    let binary_path = resolve_release_binary_path(config.binary_path.as_deref()).ok_or_else(
        || {
            anyhow::anyhow!(
                "shale binary not found; build `cargo build --release -p shale-app` or pass `--binary <PATH>`"
            )
        },
    )?;

    run_native_latency_with_binary(&binary_path, config)
}

/// Executes the native-window latency harness against an explicit `binary_path` without
/// performing the display-server preflight check (used directly by integration tests with
/// mock binaries and called by [`run_native_latency_benchmark`]).
pub fn run_native_latency_with_binary(
    binary_path: &Path,
    config: &NativeLatencyHarnessConfig,
) -> Result<NativeLatencyReport> {
    config.validate()?;
    let hardware = HardwareInfo::detect();

    let temp_dir = TempDir::new()
        .context("failed creating isolated profile temp dir for native-latency benchmark")?;
    let root = temp_dir.path();
    let home_dir = root.join("home");
    let cfg_dir = root.join("config");
    let data_dir = root.join("data");
    let cache_dir = root.join("cache");
    for dir in [&home_dir, &cfg_dir, &data_dir, &cache_dir] {
        fs::create_dir_all(dir).with_context(|| format!("failed creating {}", dir.display()))?;
    }

    let effective_db_path = stage_database(config, &data_dir)?;

    let ready_file = root.join("ready.flag");
    let capture_file = root.join("native_latency_capture.json");
    let probe_cfg_json = serde_json::to_string(&config.probe.clone().sanitized())
        .context("failed serializing NativeLatencyBenchConfig")?;

    let mut cmd = Command::new(binary_path);
    cmd.arg("--db").arg(&effective_db_path);
    cmd.args(&config.extra_args);
    cmd.env("HOME", &home_dir)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("APPDATA", &cfg_dir)
        .env("LOCALAPPDATA", &data_dir)
        .env("USERPROFILE", &home_dir)
        .env(SHALE_BENCH_READY_FILE_ENV, &ready_file)
        .env(SHALE_BENCH_LATENCY_OUT_ENV, &capture_file)
        .env(SHALE_BENCH_LATENCY_CONFIG_ENV, &probe_cfg_json)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let launch_t0 = Instant::now();
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed spawning '{}' for native-latency benchmark",
            binary_path.display()
        )
    })?;
    let pid = child.id();

    let deadline = launch_t0 + Duration::from_millis(config.timeout_ms);
    let mut cold_start_first_frame_ms: Option<f64> = None;
    let mut capture_ready = false;

    while Instant::now() < deadline {
        if cold_start_first_frame_ms.is_none() && ready_file.is_file() {
            cold_start_first_frame_ms = Some(launch_t0.elapsed().as_secs_f64() * 1_000.0);
        }
        if capture_file.is_file() {
            capture_ready = true;
            // Give the app a brief window to finish its clean shutdown & WAL checkpoint.
            let exit_grace = Instant::now() + Duration::from_secs(3);
            while Instant::now() < exit_grace {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            break;
        }
        if let Ok(Some(_)) = child.try_wait() {
            capture_ready = capture_file.is_file();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    if matches!(child.try_wait(), Ok(None)) {
        terminate_process_tree(pid);
        let _ = child.kill();
    }
    let output = child.wait_with_output().ok();

    if !capture_ready {
        let stderr_tail = output
            .as_ref()
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "no stderr output".to_owned());
        bail!(
            "native-latency capture file '{}' was not written within {} ms (stderr: {})",
            capture_file.display(),
            config.timeout_ms,
            stderr_tail
        );
    }

    let raw = fs::read_to_string(&capture_file).with_context(|| {
        format!(
            "failed reading native latency capture '{}'",
            capture_file.display()
        )
    })?;
    let capture: NativeLatencyCapture = serde_json::from_str(&raw).with_context(|| {
        format!(
            "failed parsing native latency capture JSON from '{}'",
            capture_file.display()
        )
    })?;

    Ok(evaluate_native_latency_capture(
        capture,
        hardware,
        binary_path.display().to_string(),
        config.seed,
        cold_start_first_frame_ms,
        config.desktop_budgets,
    ))
}

/// Formats a [`NativeLatencyReport`] as pretty-printed JSON.
pub fn format_native_latency_json(report: &NativeLatencyReport) -> Result<String> {
    let mut json = serde_json::to_string_pretty(report)
        .context("failed serializing NativeLatencyReport to JSON")?;
    json.push('\n');
    Ok(json)
}

/// Formats a [`NativeLatencyReport`] as an honest, publication-grade Markdown report
/// keeping CPU-only measurements strictly separate from native frame-presentation timings.
#[must_use]
pub fn format_native_latency_markdown(report: &NativeLatencyReport) -> String {
    let hw = &report.hardware;
    let cap = &report.capture;
    let m = &report.metrics;
    let ev = &report.evaluation;

    let mut md = String::with_capacity(4096);
    md.push_str("# Shale Native Keystroke & 10k Scroll Presentation Latency Report\n\n");
    if report.software_rasterizer {
        md.push_str(
            "> **Environment Notice:** Captured under a **software rasterizer** (`Xvfb`/Lavapipe). Presentation timings reflect software rendering rather than hardware Metal/Vulkan/DirectX GPUs.\n\n",
        );
    }

    md.push_str("## Host, Display & Instrumentation Disclosure\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Timestamp (UTC) | `{}` |", hw.timestamp_utc);
    let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
    let _ = writeln!(md, "| Architecture | `{}` |", hw.arch);
    let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
    let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
    let _ = writeln!(md, "| Graphics / Display | {} |", hw.gpu_and_display);
    let _ = writeln!(md, "| Build Profile | `{}` |", cap.build_profile);
    let _ = writeln!(md, "| Target Binary | `{}` |", report.binary_path);
    let _ = writeln!(md, "| Active Thread Messages | {} |", cap.message_count);
    let _ = writeln!(
        md,
        "| Viewport | {:.0}×{:.0} px |",
        cap.viewport_width_px, cap.viewport_height_px
    );
    match (cap.display_refresh_hz, cap.display_refresh_interval_ms) {
        (Some(hz), Some(ms)) => {
            let _ = writeln!(md, "| Display Refresh | {hz:.1} Hz ({ms:.2} ms/frame) |");
        }
        _ => {
            md.push_str(
                "| Display Refresh | unavailable (using 12.5 ms dropped-frame fallback) |\n",
            );
        }
    }
    let _ = writeln!(md, "| Clock Domain | `{}` |", cap.clock_domain);
    let _ = writeln!(
        md,
        "| Presentation Boundary | `{}` |",
        cap.present_boundary_method
    );
    let _ = writeln!(
        md,
        "| Dispatch Paths | keystroke=`{}`, scroll=`{}` |",
        cap.keystroke_dispatch_mode, cap.scroll_dispatch_mode
    );
    if let Some(cold_ms) = report.cold_start_first_frame_ms {
        let _ = writeln!(
            md,
            "| First-Frame Readiness (`SHALE_BENCH_READY_FILE`) | {cold_ms:.2} ms |"
        );
    }
    let _ = writeln!(
        md,
        "| Overall Hardware Target Verdict | **{}** |\n",
        ev.verdict.label()
    );

    md.push_str("## 1. Native Frame-Presentation Latency (Same Clock Domain)\n\n");
    md.push_str(
        "Each input is correlated with the **first frame visibly painting its change**, ignoring unrelated paints. Latency ends when `present()` has submitted that frame; GPU completion and scan-out follow and are not included. Discrete inputs and uninterrupted continuous scrolling are measured separately.\n\n",
    );
    md.push_str("| Metric | Samples | Hardware Target | p50 | p95 | p99 | Max | Status |\n");
    md.push_str("| --- | ---: | --- | ---: | ---: | ---: | ---: | :---: |\n");

    write_stats_row(
        &mut md,
        "Keystroke -> Frame Presented",
        m.keystroke_input_to_present_ms,
        &format!("p95 <= {:.1} ms", ev.keystroke_p95_budget_ms),
        ev.keystroke_verdict.label(),
    );
    write_stats_row(
        &mut md,
        "Keystroke -> Frame Presented, Without Display Wait",
        m.keystroke_app_latency_ms,
        "app share of the latency",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Keystroke Wait For Display Refresh",
        m.keystroke_display_wait_ms,
        "display share, up to one refresh interval",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Keystroke -> First Correlated Paint Commit",
        m.keystroke_input_to_paint_ms,
        "diagnostic (pre-present)",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Discrete 1-Page Scroll -> Frame Presented",
        m.discrete_scroll_input_to_present_ms,
        "discrete diagnostic (separate from continuous)",
        if ev.discrete_scroll_all_correlated {
            "INFO"
        } else {
            "FAIL"
        },
    );
    write_stats_row(
        &mut md,
        "Discrete 1-Page Scroll -> Frame Presented, Without Display Wait",
        m.discrete_scroll_app_latency_ms,
        "app share of the latency",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Discrete 1-Page Scroll -> First Correlated Paint Commit",
        m.discrete_scroll_input_to_paint_ms,
        "diagnostic (pre-present)",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Continuous 10k Scroll Frame Interval (Active Only)",
        m.continuous_scroll_frame_interval_ms,
        &format!(
            "p50 <= {:.1} ms (limit {:.2} ms) & p95 <= {:.1} ms",
            ev.scroll_p50_budget_ms, ev.scroll_p50_limit_ms, ev.scroll_p95_budget_ms
        ),
        ev.continuous_scroll_verdict.label(),
    );

    md.push_str("\n### Correlation & Verification Checks\n\n");
    let _ = writeln!(
        md,
        "- **Keystrokes in order:** {} (`{}` expected, `{}` observed; {}/{} correlated; {} unrelated frame(s) skipped)",
        if ev.keystroke_ordered { "YES" } else { "NO" },
        cap.expected_typed_text.len(),
        cap.observed_typed_text.len(),
        m.keystroke_correlated,
        m.keystroke_total,
        m.keystroke_skipped_unrelated_frames
    );
    let _ = writeln!(
        md,
        "- **Discrete one-page scrolls:** {}/{} correlated ({} unrelated frame(s) skipped)",
        m.discrete_scroll_correlated,
        m.discrete_scroll_total,
        m.discrete_scroll_skipped_unrelated_frames
    );
    let fps_str = m
        .continuous_scroll_effective_fps_p50
        .map_or_else(|| "n/a".to_owned(), |fps| format!("{fps:.1} Hz median"));
    let _ = writeln!(
        md,
        "- **Uninterrupted continuous scroll:** {} consecutive active frames (zero idle gaps), {} visible scroll position changes, effective pace {fps_str}, {} active stall(s) > {:.1} ms, {} estimated dropped frame(s) > {:.2} ms\n",
        cap.continuous_scroll.frames_driven,
        m.continuous_scroll_position_changes,
        m.continuous_scroll_stalls_over_threshold,
        cap.continuous_scroll.stall_threshold_ms,
        m.continuous_scroll_estimated_dropped_frames,
        cap.continuous_scroll.dropped_frame_threshold_ms
    );

    md.push_str("## 2. CPU-Only Timing Breakdown (Strictly Separate from Presentation)\n\n");
    md.push_str("| CPU-Only Metric | Samples | p50 | p95 | p99 | Max |\n");
    md.push_str("| --- | ---: | ---: | ---: | ---: | ---: |\n");
    write_cpu_row(
        &mut md,
        "Keystroke Synchronous Dispatch CPU",
        m.keystroke_cpu_dispatch_ms,
    );
    write_cpu_row(
        &mut md,
        "Keystroke Correlated Frame Render+Paint CPU",
        m.keystroke_frame_cpu_ms,
    );
    write_cpu_row(
        &mut md,
        "Discrete Scroll Synchronous Dispatch CPU",
        m.discrete_scroll_cpu_dispatch_ms,
    );
    write_cpu_row(
        &mut md,
        "Discrete Scroll Correlated Frame Render+Paint CPU",
        m.discrete_scroll_frame_cpu_ms,
    );
    write_cpu_row(
        &mut md,
        "Continuous Scroll Active Frame Render+Paint CPU",
        m.continuous_scroll_frame_cpu_ms,
    );

    md.push_str("\n## 3. Active Continuous-Scroll Stalls\n\n");
    if cap.continuous_scroll.active_stalls.is_empty() {
        let _ = writeln!(
            md,
            "No active stalls exceeding {:.1} ms detected across {} uninterrupted frames.\n",
            cap.continuous_scroll.stall_threshold_ms, cap.continuous_scroll.frames_driven
        );
    } else {
        let _ = writeln!(
            md,
            "Recorded {} stall(s) (showing up to {} entries) exceeding {:.1} ms during uninterrupted active scrolling:\n",
            cap.continuous_scroll.stalls_over_threshold,
            cap.continuous_scroll.active_stalls.len(),
            cap.continuous_scroll.stall_threshold_ms
        );
        md.push_str("| Active Frame # | Presentation Interval (ms) | CPU Render+Paint (ms) | Scroll Top Item # |\n");
        md.push_str("| ---: | ---: | ---: | ---: |\n");
        for stall in &cap.continuous_scroll.active_stalls {
            let _ = writeln!(
                md,
                "| {} | {:.3} | {:.3} | {} |",
                stall.frame_index, stall.interval_ms, stall.frame_cpu_ms, stall.scroll_top_item_ix
            );
        }
        md.push('\n');
    }

    if !ev.failure_reasons.is_empty() {
        md.push_str("## Budget Findings\n\n");
        for reason in &ev.failure_reasons {
            let _ = writeln!(md, "- {reason}");
        }
        md.push('\n');
    }

    if !ev.incomplete_reasons.is_empty() {
        md.push_str("## Not Proven By This Run\n\n");
        for reason in &ev.incomplete_reasons {
            let _ = writeln!(md, "- {reason}");
        }
        md.push('\n');
    }

    md
}

fn write_stats_row(
    md: &mut String,
    label: &str,
    stats: Option<SummaryStats>,
    budget: &str,
    status: &str,
) {
    match stats {
        Some(s) => {
            let _ = writeln!(
                md,
                "| **{label}** | {} | `{budget}` | {:.3} ms | {:.3} ms | {:.3} ms | {:.3} ms | **{status}** |",
                s.count, s.p50, s.p95, s.p99, s.max
            );
        }
        None => {
            let _ = writeln!(
                md,
                "| **{label}** | 0 | `{budget}` | — | — | — | — | **{status}** |"
            );
        }
    }
}

fn write_cpu_row(md: &mut String, label: &str, stats: Option<SummaryStats>) {
    match stats {
        Some(s) => {
            let _ = writeln!(
                md,
                "| {label} | {} | {:.3} ms | {:.3} ms | {:.3} ms | {:.3} ms |",
                s.count, s.p50, s.p95, s.p99, s.max
            );
        }
        None => {
            let _ = writeln!(md, "| {label} | 0 | — | — | — | — |");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shale_ui::{
        ActiveScrollStall, ContinuousScrollCapture, NATIVE_LATENCY_SCHEMA_VERSION,
        NativeLatencyBenchConfig,
    };

    fn sample_capture(
        keystroke_present_ms: &[f64],
        continuous_intervals_ms: &[f64],
        characters_in_order: bool,
    ) -> NativeLatencyCapture {
        let keystroke_samples: Vec<NativeLatencySample> = keystroke_present_ms
            .iter()
            .enumerate()
            .map(|(i, &present_ms)| NativeLatencySample {
                index: i,
                cpu_dispatch_ms: 0.15,
                frame_cpu_ms: 0.9,
                input_to_paint_ms: (present_ms - 4.0).max(0.5),
                input_to_present_ms: present_ms,
                display_wait_ms: (present_ms - 5.0).clamp(0.0, 8.333),
                skipped_unrelated_frames: usize::from(i % 4 == 0),
                correlated: true,
                detail: "a".to_owned(),
            })
            .collect();

        let discrete_scroll_samples: Vec<NativeLatencySample> = (0..5)
            .map(|i| NativeLatencySample {
                index: i,
                cpu_dispatch_ms: 0.25,
                frame_cpu_ms: 1.4,
                input_to_paint_ms: 3.1,
                input_to_present_ms: 9.8,
                display_wait_ms: 6.0,
                skipped_unrelated_frames: 0,
                correlated: true,
                detail: format!("{}->{}", 9900 - i * 10, 9890 - i * 10),
            })
            .collect();

        let mut active_stalls = Vec::new();
        let mut stalls_over = 0usize;
        let mut dropped = 0usize;
        for (idx, &ms) in continuous_intervals_ms.iter().enumerate() {
            if ms > 12.0 {
                stalls_over += 1;
                active_stalls.push(ActiveScrollStall {
                    frame_index: idx,
                    interval_ms: ms,
                    frame_cpu_ms: 1.5,
                    scroll_top_item_ix: 5000usize.saturating_sub(idx * 2),
                });
            }
            if ms > 12.5 {
                dropped += 1;
            }
        }

        NativeLatencyCapture {
            schema_version: NATIVE_LATENCY_SCHEMA_VERSION,
            clock_domain: "std::time::Instant".to_owned(),
            present_boundary_method: shale_ui::PRESENT_BOUNDARY_METHOD.to_owned(),
            platform: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            build_profile: "release".to_owned(),
            message_count: 10_000,
            viewport_width_px: 1440.0,
            viewport_height_px: 900.0,
            display_refresh_interval_ms: Some(8.333),
            display_refresh_hz: Some(120.0),
            keystroke_dispatch_mode: KEYSTROKE_DISPATCH_NATIVE.to_owned(),
            scroll_dispatch_mode: SCROLL_DISPATCH_NATIVE.to_owned(),
            config: NativeLatencyBenchConfig::default(),
            expected_typed_text: "shale".to_owned(),
            observed_typed_text: if characters_in_order {
                "shale".to_owned()
            } else {
                "sha".to_owned()
            },
            characters_in_order,
            keystroke_samples,
            discrete_scroll_samples,
            continuous_scroll: ContinuousScrollCapture {
                frames_driven: continuous_intervals_ms.len(),
                frame_intervals_ms: continuous_intervals_ms.to_vec(),
                frame_cpu_ms: vec![1.2; continuous_intervals_ms.len()],
                stall_threshold_ms: 12.0,
                dropped_frame_threshold_ms: 12.5,
                stalls_over_threshold: stalls_over,
                estimated_dropped_frames: dropped,
                scroll_position_changes: continuous_intervals_ms.len(),
                active_stalls,
            },
        }
    }

    #[test]
    fn evaluate_capture_passes_when_all_hardware_budgets_met() {
        let capture = sample_capture(
            &[6.5, 7.1, 7.8, 8.2, 8.9, 9.1, 9.4],
            &[8.2, 8.3, 8.3, 8.4, 8.3, 8.3, 8.5, 8.3],
            true,
        );
        let report = evaluate_native_latency_capture(
            capture,
            HardwareInfo::detect(),
            "target/release/shale".to_owned(),
            DEFAULT_SEED,
            Some(95.0),
            DesktopBudgets::default(),
        );
        assert!(
            report.evaluation.passed,
            "expected pass: {:?}",
            report.evaluation
        );
        assert!(report.evaluation.keystroke_present_within_budget);
        assert!(report.evaluation.continuous_scroll_p50_within_budget);
        assert!(report.evaluation.continuous_scroll_p95_within_budget);
        assert!(report.evaluation.continuous_scroll_zero_active_stalls);

        let md = format_native_latency_markdown(&report);
        assert!(md.contains("Native Frame-Presentation Latency"));
        assert!(md.contains("CPU-Only Timing Breakdown (Strictly Separate from Presentation)"));
        assert!(md.contains("No active stalls exceeding 12.0 ms"));
        assert!(md.contains("std::time::Instant"));

        let json = format_native_latency_json(&report).expect("format json");
        let parsed: NativeLatencyReport = serde_json::from_str(&json).expect("parse json");
        assert_eq!(parsed.evaluation, report.evaluation);
    }

    #[test]
    fn evaluate_capture_flags_keystroke_budget_and_active_scroll_stalls() {
        let capture = sample_capture(
            &[21.0, 22.1, 23.0, 26.3, 22.0],
            &[8.3, 8.3, 18.7, 8.3, 25.4, 8.3],
            true,
        );
        let report = evaluate_native_latency_capture(
            capture,
            HardwareInfo::detect(),
            "target/release/shale".to_owned(),
            DEFAULT_SEED,
            None,
            DesktopBudgets::default(),
        );
        assert!(!report.evaluation.passed);
        assert!(!report.evaluation.keystroke_present_within_budget);
        assert!(!report.evaluation.continuous_scroll_zero_active_stalls);
        assert_eq!(report.metrics.continuous_scroll_stalls_over_threshold, 2);
        assert_eq!(report.capture.continuous_scroll.active_stalls.len(), 2);

        let md = format_native_latency_markdown(&report);
        assert!(md.contains("Active Continuous-Scroll Stalls"));
        assert!(md.contains("18.700"));
        assert!(md.contains("25.400"));
        assert!(md.contains("Budget Findings"));
    }

    fn evaluate(capture: NativeLatencyCapture) -> NativeLatencyBudgetEvaluation {
        evaluate_native_latency_capture(
            capture,
            HardwareInfo::detect(),
            "target/release/shale".to_owned(),
            DEFAULT_SEED,
            None,
            DesktopBudgets::default(),
        )
        .evaluation
    }

    #[test]
    fn perfect_120hz_scroll_passes_and_a_slower_pace_fails() {
        let perfect = evaluate(sample_capture(&[7.0; 20], &[1_000.0 / 120.0; 120], true));
        assert_eq!(perfect.verdict, NativeLatencyVerdict::Pass, "{perfect:?}");
        // The documented budget itself is unchanged.
        assert_eq!(perfect.scroll_p50_budget_ms, 8.3);
        assert!((perfect.scroll_p50_limit_ms - 8.5).abs() < 1e-9);

        // 116 FPS on a 120 Hz display is a real miss, not timer jitter.
        let slower = evaluate(sample_capture(&[7.0; 20], &[8.6; 120], true));
        assert_eq!(slower.verdict, NativeLatencyVerdict::Fail);
        assert_eq!(slower.continuous_scroll_verdict, NativeLatencyVerdict::Fail);
        assert_eq!(slower.keystroke_verdict, NativeLatencyVerdict::Pass);
    }

    #[test]
    fn fallback_input_or_a_motionless_scroll_is_never_a_pass() {
        let good = || sample_capture(&[7.0; 20], &[8.2; 120], true);
        assert!(evaluate(good()).passed);

        let mut typed_by_fallback = good();
        typed_by_fallback.keystroke_dispatch_mode = "composer_state_fallback".to_owned();
        let mut scrolled_by_fallback = good();
        scrolled_by_fallback.scroll_dispatch_mode = "scroller_state_fallback".to_owned();
        let mut motionless = good();
        motionless.continuous_scroll.scroll_position_changes = 0;
        let mut mostly_motionless = good();
        mostly_motionless.continuous_scroll.scroll_position_changes = 30;
        let mut locked_to_ticks = good();
        locked_to_ticks.config.discrete_input_gap_ms = 0;

        for (capture, reason) in [
            (typed_by_fallback, "composer_state_fallback"),
            (scrolled_by_fallback, "scroller_state_fallback"),
            (motionless, "only 0 of 120 frames"),
            (mostly_motionless, "only 30 of 120 frames"),
            (locked_to_ticks, "display tick itself"),
        ] {
            let evaluation = evaluate(capture);
            assert_eq!(evaluation.verdict, NativeLatencyVerdict::Incomplete);
            assert!(!evaluation.passed);
            assert!(
                evaluation
                    .incomplete_reasons
                    .iter()
                    .any(|r| r.contains(reason)),
                "missing {reason:?}: {evaluation:?}"
            );
        }
    }

    #[test]
    fn slow_or_unknown_display_is_incomplete_unless_the_app_itself_is_slow() {
        let on_display = |refresh_ms: Option<f64>, app_ms: f64, wait_ms: f64, interval_ms: f64| {
            let mut capture = sample_capture(&[app_ms + wait_ms; 20], &[interval_ms; 120], true);
            for sample in &mut capture.keystroke_samples {
                sample.display_wait_ms = wait_ms;
            }
            capture.display_refresh_interval_ms = refresh_ms;
            capture.display_refresh_hz = refresh_ms.map(|ms| 1_000.0 / ms);
            // What the probe records on such a display.
            let threshold = shale_ui::active_stall_threshold_ms(12.0, refresh_ms);
            let stalled = interval_ms > threshold;
            capture.continuous_scroll.stall_threshold_ms = threshold;
            capture.continuous_scroll.stalls_over_threshold = usize::from(stalled) * 120;
            capture.continuous_scroll.active_stalls.clear();
            evaluate(capture)
        };

        let healthy_60hz = on_display(Some(16.667), 3.0, 15.0, 16.667);
        assert_eq!(healthy_60hz.verdict, NativeLatencyVerdict::Incomplete);
        assert!(healthy_60hz.failure_reasons.is_empty(), "{healthy_60hz:?}");

        let slow_app_60hz = on_display(Some(16.667), 11.0, 15.0, 33.3);
        assert_eq!(slow_app_60hz.keystroke_verdict, NativeLatencyVerdict::Fail);
        assert_eq!(
            slow_app_60hz.continuous_scroll_verdict,
            NativeLatencyVerdict::Fail
        );

        // On 120 Hz the target is reachable, so the whole latency counts, wait included.
        let late_120hz = on_display(Some(8.333), 4.0, 7.9, 8.333);
        assert_eq!(late_120hz.keystroke_verdict, NativeLatencyVerdict::Fail);

        let unknown = on_display(None, 18.0, 0.0, 16.667);
        assert_eq!(unknown.verdict, NativeLatencyVerdict::Incomplete);
    }

    #[test]
    fn seeded_thread_keeps_every_message_on_the_active_path() {
        for seed in 1..=20 {
            let config = NativeLatencyHarnessConfig {
                seed,
                messages: 200,
                per_chat: 200,
                ..NativeLatencyHarnessConfig::default()
            };
            let corpus = crate::seed::generate_corpus(native_latency_seed_config(&config))
                .expect("generate corpus");
            for conversation in corpus.conversations {
                let tree = conversation.into_tree().expect("conversation tree");
                assert_eq!(
                    tree.conversation()
                        .active_leaf
                        .map_or(0, |leaf| tree.active_path(leaf).len()),
                    200,
                    "seed {seed}"
                );
            }
        }
    }

    #[test]
    fn staged_database_keeps_messages_that_are_only_in_the_wal() {
        let dir = TempDir::new().expect("tempdir");
        let source = dir.path().join("open.db");
        let writer = rusqlite::Connection::open(&source).expect("open source");
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE t (x); INSERT INTO t VALUES (1), (2);",
            )
            .expect("write to WAL");

        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).expect("profile dir");
        let config = NativeLatencyHarnessConfig {
            db_path: Some(source),
            ..NativeLatencyHarnessConfig::default()
        };
        let staged = stage_database(&config, &profile).expect("stage database");
        let rows: i64 = rusqlite::Connection::open(staged)
            .and_then(|db| db.query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0)))
            .expect("read staged copy");
        assert_eq!(rows, 2);
    }

    #[test]
    fn evaluate_capture_flags_out_of_order_keystrokes() {
        let capture = sample_capture(&[5.0, 6.0, 7.0], &[8.2, 8.2, 8.2], false);
        let report = evaluate_native_latency_capture(
            capture,
            HardwareInfo::detect(),
            "target/release/shale".to_owned(),
            DEFAULT_SEED,
            None,
            DesktopBudgets::default(),
        );
        assert!(!report.evaluation.passed);
        assert!(!report.evaluation.keystroke_ordered);
        assert!(
            report
                .evaluation
                .failure_reasons
                .iter()
                .any(|r| r.contains("out of order"))
        );
    }
}
