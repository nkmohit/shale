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
//! The verdict is `PASS`, `FAIL` or `INCOMPLETE` ([`NativeLatencyVerdict`]).
//!
//! - **Always `INCOMPLETE`, however good or bad the numbers are:** the thread or the number of
//!   samples was smaller than the targets describe ([`MIN_THREAD_MESSAGES`],
//!   [`MIN_KEYSTROKE_SAMPLES`], [`MIN_DISCRETE_SCROLL_SAMPLES`], [`MIN_CONTINUOUS_SCROLL_FRAMES`];
//!   too few samples affect only their own part), a limit was changed (not a budget run), the
//!   system held back frames (background window, Low Power Mode, heat), or the display refresh rate
//!   is unknown.
//! - **Never `PASS`, but still `FAIL` when a full-size run is too slow or an input never reached a
//!   frame:** input used a fallback instead of GPUI dispatch, the thread did not scroll, inputs were
//!   sent on the display tick, or the display is too slow for the target. On such a display only the
//!   app's own share can fail.
//! - **`FAIL` in every run:** typed text that comes out wrong, because no missing data explains it.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shale_ui::{
    DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME, DEFAULT_MAX_WAIT_FRAMES_PER_INPUT,
    DEFAULT_STALL_THRESHOLD_MS, KEYSTROKE_DISPATCH_NATIVE, NATIVE_LATENCY_SCHEMA_VERSION,
    NativeLatencyBenchConfig, NativeLatencyCapture, NativeLatencySample, SCROLL_DISPATCH_NATIVE,
    SystemFrameLimit, dropped_frame_threshold_ms,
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
use crate::ui_gates::read_log_tail;

/// Environment variable consumed by `shale` to write the native latency capture JSON.
pub const SHALE_BENCH_LATENCY_OUT_ENV: &str = "SHALE_BENCH_LATENCY_OUT";

/// Environment variable consumed by `shale` to configure the opt-in native latency probe.
pub const SHALE_BENCH_LATENCY_CONFIG_ENV: &str = "SHALE_BENCH_LATENCY_CONFIG";

/// Environment variable consumed by `shale` to signal first-frame readiness.
pub const SHALE_BENCH_READY_FILE_ENV: &str = "SHALE_BENCH_READY_FILE";

/// Default timeout in ms waiting for a native latency benchmark run to complete.
pub const DEFAULT_NATIVE_LATENCY_TIMEOUT_MS: u64 = 60_000;

/// Smallest thread that the hardware targets describe (#362). A shorter one is `INCOMPLETE`.
pub const MIN_THREAD_MESSAGES: usize = 10_000;

/// Fewest keystrokes that can prove or miss the target (the #362 workload).
pub const MIN_KEYSTROKE_SAMPLES: usize = 20;

/// Fewest one-page scrolls that can show that every input reaches a frame (the #362 workload).
pub const MIN_DISCRETE_SCROLL_SAMPLES: usize = 30;

/// Fewest continuous-scroll frames that can prove or miss the target.
pub const MIN_CONTINUOUS_SCROLL_FRAMES: usize = 120;

/// Relative timer tolerance on the continuous-scroll median, see [`scroll_p50_limit_ms`].
const SCROLL_P50_TOLERANCE: f64 = 0.02;

/// Why [`scroll_p50_limit_ms`] is above the documented budget, for the report and `--help`.
pub const SCROLL_P50_LIMIT_EXPLANATION: &str = "a perfect 120 Hz display shows a frame every 8.333 ms, and 2% is added for timer jitter. A dropped frame takes about 16.7 ms, so this cannot hide one.";

/// When a run that can never be a `PASS` is still a `FAIL`, for the report and `--help`.
pub const SLOW_RUN_FAILS_EXPLANATION: &str = "In four cases a run is never a PASS, but at full size it is still a FAIL when it is too slow or when an input never reached a frame: input used a fallback, the thread did not scroll, inputs were sent on the display tick, or the display is too slow and the app's own share is over the limit.";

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
///
/// These are the recorded numbers of the run, whichever path the input took. Only
/// [`NativeLatencyBudgetEvaluation`] says what they prove.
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
///
/// Each check is `Some(true)` only when the run proves it, `Some(false)` for a miss that counts,
/// and `None` (`null` in JSON) when the run cannot tell. A part's verdict is therefore
/// [`NativeLatencyVerdict::Fail`] exactly when one of its checks is `Some(false)`, and
/// [`NativeLatencyVerdict::Pass`] exactly when all of them are `Some(true)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencyBudgetEvaluation {
    pub keystroke_p95_budget_ms: f64,
    pub scroll_p50_budget_ms: f64,
    /// Limit applied to the measured median, see [`scroll_p50_limit_ms`].
    pub scroll_p50_limit_ms: f64,
    pub scroll_p95_budget_ms: f64,
    pub keystroke_present_within_budget: Option<bool>,
    pub keystroke_ordered: Option<bool>,
    pub keystroke_all_correlated: Option<bool>,
    pub discrete_scroll_all_correlated: Option<bool>,
    pub continuous_scroll_p50_within_budget: Option<bool>,
    pub continuous_scroll_p95_within_budget: Option<bool>,
    pub continuous_scroll_zero_active_stalls: Option<bool>,
    pub keystroke_verdict: NativeLatencyVerdict,
    /// Covers only whether every one-page scroll reached a frame through a GPUI wheel event. Its
    /// timings have no target.
    pub discrete_scroll_verdict: NativeLatencyVerdict,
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
    /// Host that ran the measurement. `None` for a capture evaluated offline, which records only
    /// its platform and architecture.
    pub hardware: Option<HardwareInfo>,
    /// `None` when the measuring host is unknown.
    pub software_rasterizer: Option<bool>,
    /// Measured binary, or `None` for a capture evaluated offline.
    pub binary_path: Option<String>,
    /// Seed of the generated thread. `None` for an existing database or an offline capture.
    pub seed: Option<u64>,
    pub cold_start_first_frame_ms: Option<f64>,
    pub metrics: NativeLatencyMetrics,
    pub evaluation: NativeLatencyBudgetEvaluation,
    pub desktop_budgets: DesktopBudgets,
    pub capture: NativeLatencyCapture,
}

/// Result of one check, see [`NativeLatencyBudgetEvaluation`]. A miss can count where a good
/// result does not: input that took a shortcut and was still slow is slow.
fn check_result(met: bool, can_prove_pass: bool, can_prove_miss: bool) -> Option<bool> {
    let proven = if met { can_prove_pass } else { can_prove_miss };
    proven.then_some(met)
}

/// Names every limit or scroll distance that differs from the documented run. The targets say
/// nothing about such a run, for example when a higher stall threshold hides stalls.
fn changed_limits(config: &NativeLatencyBenchConfig, budgets: &DesktopBudgets) -> Vec<String> {
    let default_budgets = DesktopBudgets::default();
    [
        (
            "stall threshold (ms)",
            config.stall_threshold_ms,
            DEFAULT_STALL_THRESHOLD_MS,
        ),
        (
            "frames to wait for an input",
            config.max_wait_frames_per_input as f64,
            DEFAULT_MAX_WAIT_FRAMES_PER_INPUT as f64,
        ),
        (
            "scroll distance per frame (px)",
            f64::from(config.continuous_scroll_px_per_frame),
            f64::from(DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME),
        ),
        (
            "keystroke p95 budget (ms)",
            budgets.keystroke_to_glyph_p95_ms,
            default_budgets.keystroke_to_glyph_p95_ms,
        ),
        (
            "scroll p50 budget (ms)",
            budgets.scroll_frame_p50_ms,
            default_budgets.scroll_frame_p50_ms,
        ),
        (
            "scroll p95 budget (ms)",
            budgets.scroll_frame_p95_ms,
            default_budgets.scroll_frame_p95_ms,
        ),
    ]
    .into_iter()
    .filter(|(_, used, default)| used != default)
    .map(|(name, used, default)| {
        format!("not a budget run: {name} was {used} instead of {default}")
    })
    .collect()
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
///
/// `hardware` must describe the host that produced the capture, so pass `None` if that is not
/// certain.
#[must_use]
pub fn evaluate_native_latency_capture(
    capture: NativeLatencyCapture,
    hardware: Option<HardwareInfo>,
    binary_path: Option<String>,
    seed: Option<u64>,
    cold_start_first_frame_ms: Option<f64>,
    desktop_budgets: DesktopBudgets,
) -> NativeLatencyReport {
    let software_rasterizer = hardware
        .as_ref()
        .map(|host| is_software_rasterizer_env(&host.gpu_and_display));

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

    // Conditions that leave the timings of the whole run unproven, whether good or bad.
    let mut incomplete_reasons = changed_limits(&capture.config, &desktop_budgets);
    if capture.message_count < MIN_THREAD_MESSAGES {
        incomplete_reasons.push(format!(
            "the measured thread had only {} messages, the targets need at least {MIN_THREAD_MESSAGES}",
            capture.message_count
        ));
    }
    // X11 reports no rate and paces frames by a timer that may not match the window's display.
    if refresh_interval_ms.is_none() {
        incomplete_reasons.push("the display refresh rate is unknown".to_owned());
    }
    for limit in &capture.system_frame_limits {
        incomplete_reasons.push(
            match limit {
                SystemFrameLimit::WindowInactive => {
                    "the window was in the background, where frames are held back"
                }
                SystemFrameLimit::LowPowerMode => {
                    "the system was in Low Power Mode, where frames are held back"
                }
                SystemFrameLimit::ThermalPressure => {
                    "the system was too hot, so frames were held back"
                }
            }
            .to_owned(),
        );
    }
    let run_unproven = !incomplete_reasons.is_empty();

    // Keystrokes.
    let mut keystroke_failures = Vec::new();
    let mut keystroke_incomplete = Vec::new();
    let keystrokes_unproven = run_unproven || keystroke_total < MIN_KEYSTROKE_SAMPLES;
    if keystroke_total < MIN_KEYSTROKE_SAMPLES {
        keystroke_incomplete.push(format!(
            "only {keystroke_total} keystrokes were measured, the target needs at least {MIN_KEYSTROKE_SAMPLES}"
        ));
    }
    if !capture.characters_in_order {
        keystroke_failures.push(format!(
            "typed characters out of order (expected {:?}, observed {:?})",
            capture.expected_typed_text, capture.observed_typed_text
        ));
    }

    let every_keystroke_correlated = keystroke_correlated == keystroke_total;
    if !every_keystroke_correlated {
        let miss = format!(
            "only {keystroke_correlated}/{keystroke_total} keystrokes correlated with presented frames"
        );
        if keystrokes_unproven {
            keystroke_incomplete.push(miss);
        } else {
            keystroke_failures.push(miss);
        }
    }

    // The fallback writes the expected text itself, so order and correlation prove nothing.
    if capture.keystroke_dispatch_mode != KEYSTROKE_DISPATCH_NATIVE {
        keystroke_incomplete.push(format!(
            "keystrokes did not reach the composer through GPUI input dispatch (mode `{}`)",
            capture.keystroke_dispatch_mode
        ));
    }
    if capture.config.discrete_input_gap_ms == 0 {
        keystroke_incomplete.push(
            "inputs were dispatched on the display tick itself (`discrete_input_gap_ms` is 0), so the refresh wait was not sampled"
                .to_owned(),
        );
    }

    let keystroke_p95_budget_ms = desktop_budgets.keystroke_to_glyph_p95_ms;
    let keystroke_p95_met = keystroke_input_to_present_ms
        .is_some_and(|s| s.p95.is_finite() && s.p95 <= keystroke_p95_budget_ms);
    let mut keystroke_miss_counts = false;
    // Without any correlated sample, the count or the correlation above is already reported.
    if !keystroke_p95_met
        && let (Some(present), Some(app)) =
            (keystroke_input_to_present_ms, keystroke_app_latency_ms)
    {
        let miss = format!(
            "keystroke-to-present p95 {:.2} ms exceeded {keystroke_p95_budget_ms:.1} ms hardware target (p50 {:.2} ms, p95 without the display refresh wait {:.2} ms)",
            present.p95, present.p50, app.p95
        );
        match refresh_interval_ms {
            _ if keystrokes_unproven => keystroke_incomplete.push(miss),
            // Input arrives at any point of the refresh cycle, so the p95 wait alone
            // is 95% of an interval. Where that exceeds the target (60 Hz), no app
            // could meet it, and only the app's own share can be judged.
            Some(interval_ms)
                if interval_ms * 0.95 > keystroke_p95_budget_ms
                    && app.p95 <= keystroke_p95_budget_ms =>
            {
                keystroke_incomplete.push(format!(
                    "{miss}; a {:.0} Hz display cannot show the target, measure on 120 Hz or faster",
                    1_000.0 / interval_ms
                ));
            }
            _ => {
                keystroke_miss_counts = true;
                keystroke_failures.push(miss);
            }
        }
    }
    let keystrokes_can_pass = !run_unproven && keystroke_incomplete.is_empty();
    let keystroke_present_within_budget = check_result(
        keystroke_p95_met,
        // A lost keystroke has no latency, so the rest cannot show that the p95 is met.
        keystrokes_can_pass && every_keystroke_correlated,
        keystroke_miss_counts,
    );
    let keystroke_ordered = check_result(capture.characters_in_order, keystrokes_can_pass, true);
    let keystroke_all_correlated = check_result(
        every_keystroke_correlated,
        keystrokes_can_pass,
        !keystrokes_unproven,
    );
    let keystroke_verdict =
        NativeLatencyVerdict::from_findings(!keystroke_failures.is_empty(), !keystrokes_can_pass);

    // Discrete one-page scrolls.
    let mut discrete_failures = Vec::new();
    let mut discrete_incomplete = Vec::new();
    let discrete_unproven = run_unproven || discrete_scroll_total < MIN_DISCRETE_SCROLL_SAMPLES;
    if discrete_scroll_total < MIN_DISCRETE_SCROLL_SAMPLES {
        discrete_incomplete.push(format!(
            "only {discrete_scroll_total} discrete one-page scrolls were measured, the check needs at least {MIN_DISCRETE_SCROLL_SAMPLES}"
        ));
    }
    let every_scroll_correlated = discrete_scroll_correlated == discrete_scroll_total;
    if !every_scroll_correlated {
        let miss = format!(
            "only {discrete_scroll_correlated}/{discrete_scroll_total} discrete one-page scrolls correlated with presented frames"
        );
        // A thread that fits into the window has nowhere to scroll, so its inputs never change a
        // frame.
        if discrete_unproven {
            discrete_incomplete.push(miss);
        } else {
            discrete_failures.push(miss);
        }
    }
    // The fallback moves the thread itself, so a frame that shows the move proves no wheel input.
    // The capture has one mode for both scroll parts.
    let scroll_bypassed_gpui =
        (capture.scroll_dispatch_mode != SCROLL_DISPATCH_NATIVE).then(|| {
            format!(
                "scrolling did not go through GPUI wheel events (mode `{}`)",
                capture.scroll_dispatch_mode
            )
        });
    let discrete_can_pass =
        !run_unproven && discrete_incomplete.is_empty() && scroll_bypassed_gpui.is_none();
    let discrete_scroll_all_correlated = check_result(
        every_scroll_correlated,
        discrete_can_pass,
        !discrete_unproven,
    );
    let discrete_scroll_verdict =
        NativeLatencyVerdict::from_findings(!discrete_failures.is_empty(), !discrete_can_pass);

    // Continuous scroll.
    let mut scroll_failures = Vec::new();
    let mut scroll_incomplete = Vec::new();
    let frames_measured = capture.continuous_scroll.frame_intervals_ms.len();
    let scroll_unproven = run_unproven || frames_measured < MIN_CONTINUOUS_SCROLL_FRAMES;
    if frames_measured < MIN_CONTINUOUS_SCROLL_FRAMES {
        scroll_incomplete.push(format!(
            "only {frames_measured} continuous-scroll frames were measured, the target needs at least {MIN_CONTINUOUS_SCROLL_FRAMES}"
        ));
    }
    scroll_incomplete.extend(scroll_bypassed_gpui);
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
    let scroll_p50_met = continuous_scroll_frame_interval_ms
        .is_some_and(|s| s.p50.is_finite() && s.p50 <= scroll_p50_limit_ms);
    let scroll_p95_met = continuous_scroll_frame_interval_ms
        .is_some_and(|s| s.p95.is_finite() && s.p95 <= scroll_p95_budget_ms);
    let no_active_stalls = capture.continuous_scroll.stalls_over_threshold == 0;

    if let Some(s) = continuous_scroll_frame_interval_ms {
        let mut scroll_misses = Vec::new();
        if !scroll_p50_met {
            scroll_misses.push(format!(
                "continuous scroll p50 {:.2} ms exceeded {scroll_p50_budget_ms:.1} ms hardware target (limit {scroll_p50_limit_ms:.2} ms)",
                s.p50
            ));
        }
        if !scroll_p95_met {
            scroll_misses.push(format!(
                "continuous scroll p95 {:.2} ms exceeded {scroll_p95_budget_ms:.1} ms hardware target",
                s.p95
            ));
        }
        if !no_active_stalls {
            scroll_misses.push(format!(
                "detected {} active continuous-scroll stall(s) > {:.1} ms (max {:.2} ms)",
                capture.continuous_scroll.stalls_over_threshold,
                capture.continuous_scroll.stall_threshold_ms,
                s.max
            ));
        }
        // A display slower than the target paces even a perfect app over it. That leaves the
        // target unproven as long as the app kept up with the display.
        let slow_display_ms = refresh_interval_ms.filter(|interval_ms| {
            *interval_ms > scroll_p50_limit_ms
                && s.p95 <= dropped_frame_threshold_ms(refresh_interval_ms)
                && no_active_stalls
        });
        if scroll_unproven {
            scroll_incomplete.extend(scroll_misses);
        } else if let Some(interval_ms) = slow_display_ms {
            let refresh_hz = 1_000.0 / interval_ms;
            scroll_incomplete.extend(
                scroll_misses.into_iter().map(|miss| {
                    format!("{miss}; the display refreshes at only {refresh_hz:.0} Hz")
                }),
            );
        } else {
            scroll_failures.extend(scroll_misses);
        }
    }
    let scroll_can_pass = !run_unproven && scroll_incomplete.is_empty();
    // The misses were sorted together above, so they all count or none does.
    let scroll_miss_counts = !scroll_failures.is_empty();
    let continuous_scroll_p50_within_budget =
        check_result(scroll_p50_met, scroll_can_pass, scroll_miss_counts);
    let continuous_scroll_p95_within_budget =
        check_result(scroll_p95_met, scroll_can_pass, scroll_miss_counts);
    let continuous_scroll_zero_active_stalls =
        check_result(no_active_stalls, scroll_can_pass, scroll_miss_counts);
    let continuous_scroll_verdict =
        NativeLatencyVerdict::from_findings(scroll_miss_counts, !scroll_can_pass);

    let failure_reasons = [keystroke_failures, discrete_failures, scroll_failures].concat();
    incomplete_reasons.extend(keystroke_incomplete);
    incomplete_reasons.extend(discrete_incomplete);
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
            discrete_scroll_verdict,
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

/// Turns off every MCP server saved in the staged copy. The app starts enabled servers at launch
/// with their stored credentials, which a benchmark must not do.
fn disable_mcp_servers(staged: &Path) -> Result<()> {
    let disable = || -> rusqlite::Result<()> {
        let db = rusqlite::Connection::open(staged)?;
        if db.table_exists(None, "mcp_servers")? {
            db.execute("UPDATE mcp_servers SET enabled = 0", [])?;
        }
        Ok(())
    };
    disable().context("failed disabling the MCP servers in the copied benchmark database")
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
        disable_mcp_servers(&staged)?;
        Ok(staged)
    } else {
        let seeded_path = data_dir.join("scroll.db");
        let seed_cfg = native_latency_seed_config(config);
        let _ = seed_sqlite_database(seed_cfg, &seeded_path)?;
        Ok(seeded_path)
    }
}

/// Parses a capture after checking its format version, so that a file from another version is
/// refused with that reason instead of an unrelated missing field.
fn parse_capture(raw: &str, path: &Path) -> Result<NativeLatencyCapture> {
    #[derive(Deserialize)]
    struct CaptureHeader {
        schema_version: u32,
    }

    let parse_error = || {
        format!(
            "failed parsing native latency capture JSON '{}'",
            path.display()
        )
    };
    let CaptureHeader { schema_version } = serde_json::from_str(raw).with_context(parse_error)?;
    if schema_version != NATIVE_LATENCY_SCHEMA_VERSION {
        let origin = if schema_version < NATIVE_LATENCY_SCHEMA_VERSION {
            "an older"
        } else {
            "a newer"
        };
        bail!(
            "native latency capture '{}' was made by {origin} version of Shale (capture format {schema_version}, this build reads format {NATIVE_LATENCY_SCHEMA_VERSION}); record it again with `shale` and `shale-bench` built from the same version",
            path.display()
        );
    }
    serde_json::from_str(raw).with_context(parse_error)
}

/// Loads a previously written [`NativeLatencyCapture`] JSON file and evaluates it into a full
/// [`NativeLatencyReport`]. The capture may come from another computer, so nothing about the
/// current host goes into the report.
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
    let capture = parse_capture(&raw, capture_path)?;
    Ok(evaluate_native_latency_capture(
        capture,
        None,
        None,
        None,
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

    // The app logs to stdout and panics go to stderr, so both share one file.
    let app_log_path = root.join("app.log");
    let app_log = File::create(&app_log_path)
        .with_context(|| format!("failed creating {}", app_log_path.display()))?;
    let app_stderr = app_log
        .try_clone()
        .context("failed sharing the app log between stdout and stderr")?;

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
        .stdout(app_log)
        .stderr(app_stderr);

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
    let _ = child.wait();

    if !capture_ready {
        let output_tail = match read_log_tail(&app_log_path) {
            Ok(tail) if tail.trim().is_empty() => "no app output".to_owned(),
            Ok(tail) => format!("app output:\n{tail}"),
            Err(err) => format!("app output could not be read: {err}"),
        };
        bail!(
            "native-latency capture file '{}' was not written within {} ms; {}",
            capture_file.display(),
            config.timeout_ms,
            output_tail
        );
    }

    let raw = fs::read_to_string(&capture_file).with_context(|| {
        format!(
            "failed reading native latency capture '{}'",
            capture_file.display()
        )
    })?;
    let capture = parse_capture(&raw, &capture_file)?;

    Ok(evaluate_native_latency_capture(
        capture,
        Some(hardware),
        Some(binary_path.display().to_string()),
        config.db_path.is_none().then_some(config.seed),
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
    let cap = &report.capture;
    let m = &report.metrics;
    let ev = &report.evaluation;

    let mut md = String::with_capacity(4096);
    md.push_str("# Shale Native Keystroke & Scroll Presentation Latency Report\n\n");
    if report.software_rasterizer == Some(true) {
        md.push_str(
            "> **Environment Notice:** Captured under a **software rasterizer** (`Xvfb`/Lavapipe). Presentation timings reflect software rendering rather than hardware Metal/Vulkan/DirectX GPUs.\n\n",
        );
    }

    md.push_str("## Host, Display & Instrumentation Disclosure\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Captured At (UTC) | `{}` |", cap.captured_at_utc);
    if let Some(hw) = &report.hardware {
        let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
        let _ = writeln!(md, "| Architecture | `{}` |", cap.arch);
        let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
        let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
        let _ = writeln!(md, "| Graphics / Display | {} |", hw.gpu_and_display);
    } else {
        let _ = writeln!(md, "| Operating System | `{}` |", cap.platform);
        let _ = writeln!(md, "| Architecture | `{}` |", cap.arch);
        md.push_str(
            "| CPU, RAM & Graphics | unknown (evaluated offline, the capture does not record them) |\n",
        );
    }
    let _ = writeln!(md, "| Build Profile | `{}` |", cap.build_profile);
    if let Some(binary_path) = &report.binary_path {
        let _ = writeln!(md, "| Target Binary | `{binary_path}` |");
    }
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
        if ev.discrete_scroll_verdict == NativeLatencyVerdict::Pass {
            "INFO"
        } else {
            ev.discrete_scroll_verdict.label()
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
        &format!(
            "Continuous Scroll Frame Interval, {} Messages (Active Only)",
            cap.message_count
        ),
        m.continuous_scroll_frame_interval_ms,
        &format!(
            "p50 <= {:.1} ms (limit {:.2} ms) & p95 <= {:.1} ms",
            ev.scroll_p50_budget_ms, ev.scroll_p50_limit_ms, ev.scroll_p95_budget_ms
        ),
        ev.continuous_scroll_verdict.label(),
    );

    let _ = writeln!(
        md,
        "\nThe scroll median is checked against {:.2} ms, not {:.1} ms: {}",
        ev.scroll_p50_limit_ms, ev.scroll_p50_budget_ms, SCROLL_P50_LIMIT_EXPLANATION
    );
    let _ = writeln!(
        md,
        "\nBelow {MIN_THREAD_MESSAGES} messages or with a changed limit the whole run is `INCOMPLETE`. Fewer than {MIN_KEYSTROKE_SAMPLES} keystrokes, {MIN_DISCRETE_SCROLL_SAMPLES} one-page scrolls or {MIN_CONTINUOUS_SCROLL_FRAMES} scroll frames make only that part `INCOMPLETE`; another part can still be a `FAIL`. {SLOW_RUN_FAILS_EXPLANATION} Only typed text that comes out wrong is a `FAIL` in every run."
    );

    md.push_str("\n### Correlation & Verification Checks\n\n");
    let _ = writeln!(
        md,
        "- **Keystrokes in order:** {} (`{}` expected, `{}` observed; {}/{} correlated; {} unrelated frame(s) skipped)",
        match ev.keystroke_ordered {
            Some(true) => "YES",
            Some(false) => "NO",
            None => "NOT PROVEN",
        },
        cap.expected_typed_text.len(),
        cap.observed_typed_text.len(),
        m.keystroke_correlated,
        m.keystroke_total,
        m.keystroke_skipped_unrelated_frames
    );
    let _ = writeln!(
        md,
        "- **Discrete one-page scrolls:** {}/{} correlated{} ({} unrelated frame(s) skipped)",
        m.discrete_scroll_correlated,
        m.discrete_scroll_total,
        if ev.discrete_scroll_verdict == NativeLatencyVerdict::Incomplete {
            ", which proves nothing in this run"
        } else {
            ""
        },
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
            "No active stalls exceeding {:.1} ms detected across {} uninterrupted frames{}.\n",
            cap.continuous_scroll.stall_threshold_ms,
            cap.continuous_scroll.frames_driven,
            if ev.continuous_scroll_zero_active_stalls == Some(true) {
                ""
            } else {
                ", which proves nothing in this run"
            }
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
    use shale_ui::{ActiveScrollStall, ContinuousScrollCapture};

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

        let discrete_scroll_samples: Vec<NativeLatencySample> = (0..MIN_DISCRETE_SCROLL_SAMPLES)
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
            captured_at_utc: "2026-01-02T03:04:05Z".to_owned(),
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
            system_frame_limits: Vec::new(),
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
            &[6.5, 7.1, 7.8, 8.2, 9.4].repeat(4),
            &[8.2, 8.3, 8.3, 8.4, 8.3, 8.5].repeat(20),
            true,
        );
        let report = evaluate_native_latency_capture(
            capture,
            Some(HardwareInfo::detect()),
            Some("target/release/shale".to_owned()),
            Some(DEFAULT_SEED),
            Some(95.0),
            DesktopBudgets::default(),
        );
        assert!(
            report.evaluation.passed,
            "expected pass: {:?}",
            report.evaluation
        );
        assert_eq!(
            report.evaluation.keystroke_present_within_budget,
            Some(true)
        );
        assert_eq!(
            report.evaluation.continuous_scroll_p50_within_budget,
            Some(true)
        );
        assert_eq!(
            report.evaluation.continuous_scroll_p95_within_budget,
            Some(true)
        );
        assert_eq!(
            report.evaluation.continuous_scroll_zero_active_stalls,
            Some(true)
        );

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
            &[21.0, 22.1, 23.0, 26.3, 22.0].repeat(4),
            &[[8.3; 118].as_slice(), &[18.7, 25.4]].concat(),
            true,
        );
        let report = evaluate_native_latency_capture(
            capture,
            Some(HardwareInfo::detect()),
            Some("target/release/shale".to_owned()),
            Some(DEFAULT_SEED),
            None,
            DesktopBudgets::default(),
        );
        assert!(!report.evaluation.passed);
        assert_eq!(
            report.evaluation.keystroke_present_within_budget,
            Some(false)
        );
        assert_eq!(
            report.evaluation.continuous_scroll_zero_active_stalls,
            Some(false)
        );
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
            Some(HardwareInfo::detect()),
            Some("target/release/shale".to_owned()),
            Some(DEFAULT_SEED),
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
        assert!(unknown.failure_reasons.is_empty(), "{unknown:?}");

        // Good numbers prove nothing either while the rate is unknown.
        let unknown_but_fast = on_display(None, 7.0, 0.0, 8.333);
        assert_eq!(unknown_but_fast.keystroke_present_within_budget, None);
        assert_eq!(unknown_but_fast.continuous_scroll_p50_within_budget, None);
        assert_eq!(unknown_but_fast.verdict, NativeLatencyVerdict::Incomplete);
        assert_eq!(
            unknown_but_fast.incomplete_reasons,
            ["the display refresh rate is unknown"]
        );
    }

    #[test]
    fn too_small_a_workload_is_incomplete_whether_fast_or_slow() {
        use NativeLatencyVerdict::{Fail, Incomplete, Pass};

        let run =
            |messages, keystrokes: usize, frames: usize, keystroke_ms: f64, interval_ms: f64| {
                let mut capture = sample_capture(
                    &vec![keystroke_ms; keystrokes],
                    &vec![interval_ms; frames],
                    true,
                );
                capture.message_count = messages;
                let evaluation = evaluate(capture);
                assert_eq!(evaluation.passed, evaluation.verdict == Pass);
                (
                    evaluation.keystroke_verdict,
                    evaluation.continuous_scroll_verdict,
                    evaluation.verdict,
                )
            };
        let (fast, slow) = ((7.0, 8.333), (25.0, 20.0));

        // Exactly the minimum is enough for a verdict.
        assert_eq!(run(10_000, 20, 120, fast.0, fast.1), (Pass, Pass, Pass));
        assert_eq!(run(10_000, 20, 120, slow.0, slow.1), (Fail, Fail, Fail));

        for (keystroke_ms, interval_ms) in [fast, slow] {
            let (_, _, few_messages) = run(9_999, 20, 120, keystroke_ms, interval_ms);
            assert_eq!(few_messages, Incomplete);
            let (few_keystrokes, _, _) = run(10_000, 19, 120, keystroke_ms, interval_ms);
            assert_eq!(few_keystrokes, Incomplete);
            let (_, few_frames, _) = run(10_000, 20, 119, keystroke_ms, interval_ms);
            assert_eq!(few_frames, Incomplete);
        }
        assert_eq!(run(10_000, 19, 120, fast.0, fast.1).2, Incomplete);
        assert_eq!(run(10_000, 20, 119, fast.0, fast.1).2, Incomplete);
        assert_eq!(run(10_000, 0, 0, 0.0, 0.0).2, Incomplete);
    }

    #[test]
    fn inputs_without_a_frame_fail_only_when_the_run_can_prove_it() {
        use NativeLatencyVerdict::{Fail, Incomplete};

        // What the probe records for an input that times out.
        let lose = |samples: &mut Vec<NativeLatencySample>| {
            for sample in samples {
                sample.correlated = false;
            }
        };
        let evaluate_report = |capture| {
            evaluate_native_latency_capture(
                capture,
                None,
                None,
                None,
                None,
                DesktopBudgets::default(),
            )
        };
        let scroll_row = |report: &NativeLatencyReport| {
            format_native_latency_markdown(report)
                .lines()
                .find(|line| line.starts_with("| **Discrete 1-Page Scroll -> Frame Presented** |"))
                .expect("discrete scroll row")
                .to_owned()
        };

        // A short chat that fits into the window: nothing can scroll.
        let mut short_chat = sample_capture(&[7.0; 20], &[8.333; 120], true);
        short_chat.message_count = 2;
        short_chat.continuous_scroll.scroll_position_changes = 0;
        lose(&mut short_chat.discrete_scroll_samples);
        let report = evaluate_report(short_chat.clone());
        let evaluation = &report.evaluation;
        assert_eq!(evaluation.verdict, Incomplete, "{evaluation:?}");
        assert_eq!(evaluation.discrete_scroll_verdict, Incomplete);
        assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
        assert!(
            evaluation
                .incomplete_reasons
                .iter()
                .any(|r| r.contains("only 0/30 discrete one-page scrolls"))
        );
        assert!(scroll_row(&report).ends_with("| **INCOMPLETE** |"));

        // The same rule for keystrokes, in a short chat and with too few samples.
        lose(&mut short_chat.keystroke_samples);
        let mut few_keystrokes = sample_capture(&[7.0; 19], &[8.333; 120], true);
        lose(&mut few_keystrokes.keystroke_samples);
        for capture in [short_chat, few_keystrokes] {
            let evaluation = evaluate(capture);
            assert_eq!(evaluation.keystroke_verdict, Incomplete);
            assert_eq!(evaluation.verdict, Incomplete);
            assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
        }

        // In a full-size run, a lost input is the app's fault.
        let mut lost_scrolls = sample_capture(&[7.0; 20], &[8.333; 120], true);
        lose(&mut lost_scrolls.discrete_scroll_samples);
        let report = evaluate_report(lost_scrolls);
        assert_eq!(report.evaluation.discrete_scroll_verdict, Fail);
        assert_eq!(report.evaluation.verdict, Fail);
        assert!(scroll_row(&report).ends_with("| **FAIL** |"));

        let mut lost_keystrokes = sample_capture(&[7.0; 20], &[8.333; 120], true);
        lose(&mut lost_keystrokes.keystroke_samples);
        let evaluation = evaluate(lost_keystrokes);
        assert_eq!(evaluation.keystroke_verdict, Fail);
        assert_eq!(evaluation.verdict, Fail);
    }

    /// Every state of the keystrokes with every state of both scroll parts, in a run that can
    /// prove a result and in runs that cannot. No field may say more than was measured.
    #[test]
    fn no_field_of_any_part_says_more_than_was_measured() {
        use NativeLatencyVerdict::{Fail, Incomplete, Pass};
        type Change = fn(&mut NativeLatencyCapture);
        const YES: Option<bool> = Some(true);
        const NO: Option<bool> = Some(false);

        fn slow_keys(c: &mut NativeLatencyCapture) {
            for sample in &mut c.keystroke_samples {
                sample.input_to_present_ms = 25.0;
            }
        }
        fn lose_key(c: &mut NativeLatencyCapture) {
            c.keystroke_samples[3].correlated = false;
        }
        fn wrong_text(c: &mut NativeLatencyCapture) {
            c.observed_typed_text = "shlae".to_owned();
            c.characters_in_order = false;
        }
        fn fallback_keys(c: &mut NativeLatencyCapture) {
            c.keystroke_dispatch_mode = "composer_state_fallback".to_owned();
        }
        fn slow_frames(c: &mut NativeLatencyCapture) {
            c.continuous_scroll.frame_intervals_ms = vec![20.0; 120];
            c.continuous_scroll.stalls_over_threshold = 120;
        }
        fn lose_scroll(c: &mut NativeLatencyCapture) {
            c.discrete_scroll_samples[3].correlated = false;
        }
        fn fallback_scroll(c: &mut NativeLatencyCapture) {
            c.scroll_dispatch_mode = "scroller_state_fallback".to_owned();
        }
        fn motionless(c: &mut NativeLatencyCapture) {
            c.continuous_scroll.scroll_position_changes = 0;
        }

        // Changes, verdict, then the checks: p95 within budget, text in order, all correlated.
        type KeystrokeState<'a> = (
            &'a str,
            &'a [Change],
            NativeLatencyVerdict,
            [Option<bool>; 3],
        );
        let keystroke_states: [KeystrokeState<'_>; 14] = [
            ("measured", &[], Pass, [YES, YES, YES]),
            ("slow", &[slow_keys], Fail, [NO, YES, YES]),
            ("lost", &[lose_key], Fail, [None, YES, NO]),
            ("slow, lost", &[slow_keys, lose_key], Fail, [NO, YES, NO]),
            ("wrong", &[wrong_text], Fail, [YES, NO, YES]),
            ("slow, wrong", &[slow_keys, wrong_text], Fail, [NO, NO, YES]),
            ("fallback", &[fallback_keys], Incomplete, [None; 3]),
            (
                "fallback, slow",
                &[fallback_keys, slow_keys],
                Fail,
                [NO, None, None],
            ),
            (
                "fallback, lost",
                &[fallback_keys, lose_key],
                Fail,
                [None, None, NO],
            ),
            (
                "fallback, wrong",
                &[fallback_keys, wrong_text],
                Fail,
                [None, NO, None],
            ),
            (
                "on the tick",
                &[|c| c.config.discrete_input_gap_ms = 0],
                Incomplete,
                [None; 3],
            ),
            (
                "on the tick, slow",
                &[|c| c.config.discrete_input_gap_ms = 0, slow_keys],
                Fail,
                [NO, None, None],
            ),
            (
                "too few, slow",
                &[slow_keys, |c| c.keystroke_samples.truncate(19)],
                Incomplete,
                [None; 3],
            ),
            (
                "none",
                &[|c| c.keystroke_samples.clear()],
                Incomplete,
                [None; 3],
            ),
        ];
        // Changes, one-page verdict and check (all correlated), then the continuous verdict and
        // its checks: p50, p95, no stalls.
        type ScrollState<'a> = (
            &'a str,
            &'a [Change],
            (NativeLatencyVerdict, Option<bool>),
            (NativeLatencyVerdict, [Option<bool>; 3]),
        );
        let scroll_states: [ScrollState; 13] = [
            ("measured", &[], (Pass, YES), (Pass, [YES; 3])),
            ("slow", &[slow_frames], (Pass, YES), (Fail, [NO; 3])),
            (
                "stalled",
                &[|c| c.continuous_scroll.stalls_over_threshold = 1],
                (Pass, YES),
                (Fail, [YES, YES, NO]),
            ),
            ("lost", &[lose_scroll], (Fail, NO), (Pass, [YES; 3])),
            (
                "slow, lost",
                &[slow_frames, lose_scroll],
                (Fail, NO),
                (Fail, [NO; 3]),
            ),
            (
                "motionless",
                &[motionless],
                (Pass, YES),
                (Incomplete, [None; 3]),
            ),
            (
                "motionless, slow",
                &[motionless, slow_frames],
                (Pass, YES),
                (Fail, [NO; 3]),
            ),
            (
                "fallback",
                &[fallback_scroll],
                (Incomplete, None),
                (Incomplete, [None; 3]),
            ),
            (
                "fallback, slow",
                &[fallback_scroll, slow_frames],
                (Incomplete, None),
                (Fail, [NO; 3]),
            ),
            (
                "fallback, lost",
                &[fallback_scroll, lose_scroll],
                (Fail, NO),
                (Incomplete, [None; 3]),
            ),
            (
                "too few one-page scrolls",
                &[|c| c.discrete_scroll_samples.truncate(29)],
                (Incomplete, None),
                (Pass, [YES; 3]),
            ),
            (
                "too few one-page scrolls, lost",
                &[lose_scroll, |c| c.discrete_scroll_samples.truncate(29)],
                (Incomplete, None),
                (Pass, [YES; 3]),
            ),
            (
                "none",
                &[
                    |c| c.discrete_scroll_samples.clear(),
                    |c| c.continuous_scroll.frame_intervals_ms.clear(),
                ],
                (Incomplete, None),
                (Incomplete, [None; 3]),
            ),
        ];
        // The last three can prove nothing but wrong text.
        let runs: [(&str, Change, bool); 4] = [
            ("full run", |_| (), true),
            ("short thread", |c| c.message_count = 9_999, false),
            (
                "unknown display",
                |c| c.display_refresh_interval_ms = None,
                false,
            ),
            (
                "raised stall threshold",
                |c| c.config.stall_threshold_ms = 1_000.0,
                false,
            ),
        ];

        for (run, change_run, run_counts) in runs {
            for (keys, change_keys, keys_verdict, keys_checks) in keystroke_states {
                for (scroll, change_scroll, one_page, continuous) in scroll_states {
                    let case = format!("{run} / keystrokes: {keys} / scroll: {scroll}");
                    let mut capture = sample_capture(&[7.0; 20], &[8.333; 120], true);
                    change_run(&mut capture);
                    for change in change_keys.iter().chain(change_scroll) {
                        change(&mut capture);
                    }
                    let text_is_wrong = !capture.characters_in_order;
                    let report = evaluate_native_latency_capture(
                        capture,
                        None,
                        None,
                        None,
                        None,
                        DesktopBudgets::default(),
                    );

                    let (keystrokes, one_page, continuous) = if run_counts {
                        ((keys_verdict, keys_checks), one_page, continuous)
                    } else {
                        let keystrokes = if text_is_wrong {
                            (Fail, [None, NO, None])
                        } else {
                            (Incomplete, [None; 3])
                        };
                        (keystrokes, (Incomplete, None), (Incomplete, [None; 3]))
                    };
                    let verdicts = [keystrokes.0, one_page.0, continuous.0];
                    let overall = if verdicts.contains(&Fail) {
                        Fail
                    } else if verdicts.contains(&Incomplete) {
                        Incomplete
                    } else {
                        Pass
                    };

                    let ev = &report.evaluation;
                    assert_eq!(
                        (
                            ev.keystroke_verdict,
                            [
                                ev.keystroke_present_within_budget,
                                ev.keystroke_ordered,
                                ev.keystroke_all_correlated,
                            ]
                        ),
                        keystrokes,
                        "{case}: {ev:?}"
                    );
                    assert_eq!(
                        (
                            ev.discrete_scroll_verdict,
                            ev.discrete_scroll_all_correlated
                        ),
                        one_page,
                        "{case}: {ev:?}"
                    );
                    assert_eq!(
                        (
                            ev.continuous_scroll_verdict,
                            [
                                ev.continuous_scroll_p50_within_budget,
                                ev.continuous_scroll_p95_within_budget,
                                ev.continuous_scroll_zero_active_stalls,
                            ]
                        ),
                        continuous,
                        "{case}: {ev:?}"
                    );
                    assert_eq!(ev.verdict, overall, "{case}: {ev:?}");
                    assert_eq!(ev.passed, overall == Pass, "{case}");
                    assert_eq!(ev.failure_reasons.is_empty(), overall != Fail, "{case}");
                    assert_eq!(
                        ev.incomplete_reasons.is_empty(),
                        !verdicts.contains(&Incomplete)
                            && !keys.contains("fallback")
                            && !keys.contains("tick")
                            && !scroll.contains("fallback")
                            && !scroll.contains("motionless"),
                        "{case}: {ev:?}"
                    );

                    // The text report agrees with the JSON.
                    let md = format_native_latency_markdown(&report);
                    let status = |label: &str| {
                        md.lines()
                            .find(|line| line.starts_with(&format!("| **{label}")))
                            .and_then(|line| line.rsplit("**").nth(1))
                            .expect("report row")
                    };
                    assert_eq!(
                        status("Keystroke -> Frame Presented**"),
                        keystrokes.0.label(),
                        "{case}"
                    );
                    assert_eq!(
                        status("Discrete 1-Page Scroll -> Frame Presented**"),
                        match one_page.0 {
                            Pass => "INFO",
                            other => other.label(),
                        },
                        "{case}"
                    );
                    assert_eq!(
                        status("Continuous Scroll Frame Interval"),
                        continuous.0.label(),
                        "{case}"
                    );
                    let order = match keystrokes.1[1] {
                        Some(true) => "YES",
                        Some(false) => "NO",
                        None => "NOT PROVEN",
                    };
                    assert!(
                        md.contains(&format!("- **Keystrokes in order:** {order} (")),
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_run_with_a_changed_limit_is_not_a_budget_run() {
        type Change = fn(&mut NativeLatencyBenchConfig, &mut DesktopBudgets);
        let changes: [(&str, Change); 7] = [
            ("stall threshold", |c, _| c.stall_threshold_ms = 1_000.0),
            ("stall threshold", |c, _| c.stall_threshold_ms = 5.0),
            ("frames to wait", |c, _| c.max_wait_frames_per_input = 600),
            ("scroll distance", |c, _| {
                c.continuous_scroll_px_per_frame = 1.0
            }),
            ("keystroke p95 budget", |_, b| {
                b.keystroke_to_glyph_p95_ms = 50.0
            }),
            ("scroll p50 budget", |_, b| b.scroll_frame_p50_ms = 16.6),
            ("scroll p95 budget", |_, b| b.scroll_frame_p95_ms = 50.0),
        ];
        for (name, change) in changes {
            for (keystroke_ms, interval_ms) in [(7.0, 8.333), (60.0, 60.0)] {
                let mut capture = sample_capture(&[keystroke_ms; 20], &[interval_ms; 120], true);
                let mut budgets = DesktopBudgets::default();
                change(&mut capture.config, &mut budgets);
                let evaluation =
                    evaluate_native_latency_capture(capture, None, None, None, None, budgets)
                        .evaluation;
                assert_eq!(evaluation.verdict, NativeLatencyVerdict::Incomplete);
                assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
                assert!(
                    evaluation.incomplete_reasons[0]
                        .starts_with(&format!("not a budget run: {name}")),
                    "{evaluation:?}"
                );
            }
        }
    }

    #[test]
    fn capture_of_another_format_version_is_refused_with_the_reason() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("capture.json");
        let load_error = |json: &serde_json::Value| {
            fs::write(&path, json.to_string()).expect("write");
            let err = load_and_evaluate_capture_file(&path, DesktopBudgets::default())
                .expect_err("capture must be refused");
            format!("{err:#}")
        };
        let current = serde_json::to_value(sample_capture(&[7.0; 20], &[8.333; 120], true))
            .expect("serialize");

        // Version 2 had no capture time.
        let mut older = current.clone();
        older["schema_version"] = 2.into();
        older
            .as_object_mut()
            .expect("object")
            .remove("captured_at_utc");
        let message = load_error(&older);
        assert!(message.contains("made by an older version"), "{message}");
        assert!(message.contains("capture format 2"), "{message}");
        assert!(message.contains("record it again"), "{message}");
        assert!(!message.contains("missing field"), "{message}");

        // The same fields do not make another version readable.
        let mut newer = current;
        newer["schema_version"] = (NATIVE_LATENCY_SCHEMA_VERSION + 1).into();
        let message = load_error(&newer);
        assert!(message.contains("made by a newer version"), "{message}");
    }

    #[test]
    fn frames_held_back_by_the_system_do_not_blame_the_app() {
        for limit in [
            SystemFrameLimit::WindowInactive,
            SystemFrameLimit::LowPowerMode,
            SystemFrameLimit::ThermalPressure,
        ] {
            for (keystroke_ms, interval_ms) in [(40.0, 33.3), (7.0, 8.333)] {
                let mut capture = sample_capture(&[keystroke_ms; 20], &[interval_ms; 120], true);
                capture.system_frame_limits = vec![limit];
                let evaluation = evaluate(capture);
                assert_eq!(evaluation.verdict, NativeLatencyVerdict::Incomplete);
                assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
            }
        }
    }

    #[test]
    fn report_names_the_real_message_count_and_explains_the_median_limit() {
        let mut capture = sample_capture(&[7.0; 20], &[8.333; 120], true);
        capture.message_count = 60;
        let report = evaluate_native_latency_capture(
            capture,
            None,
            None,
            None,
            None,
            DesktopBudgets::default(),
        );
        let md = format_native_latency_markdown(&report);
        assert!(
            md.contains(
                "| **Continuous Scroll Frame Interval, 60 Messages (Active Only)** | 120 |"
            )
        );
        assert!(!md.contains("10k"), "{md}");
        assert!(md.contains("| **INCOMPLETE** |"));
        assert!(md.contains("checked against 8.50 ms, not 8.3 ms"));
        assert!(md.contains(SCROLL_P50_LIMIT_EXPLANATION));
    }

    #[test]
    fn offline_report_describes_the_capture_and_not_the_evaluating_host() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("capture.json");
        let mut capture = sample_capture(&[7.0; 20], &[8.333; 120], true);
        // Values that no evaluating host can have.
        capture.platform = "other-os".to_owned();
        capture.arch = "other-arch".to_owned();
        fs::write(&path, serde_json::to_vec(&capture).expect("serialize")).expect("write");

        let report = load_and_evaluate_capture_file(&path, DesktopBudgets::default())
            .expect("evaluate capture");
        assert!(report.evaluation.passed);
        assert_eq!(report.hardware, None);
        assert_eq!(report.software_rasterizer, None);
        assert_eq!(report.seed, None);

        let md = format_native_latency_markdown(&report);
        assert!(md.contains("| Captured At (UTC) | `2026-01-02T03:04:05Z` |"));
        assert!(md.contains("| Operating System | `other-os` |"));
        assert!(md.contains("| Architecture | `other-arch` |"));
        assert!(md.contains("| CPU, RAM & Graphics | unknown"));
        assert!(!md.contains(&HardwareInfo::detect().cpu_model));
    }

    #[test]
    fn staged_database_has_no_enabled_mcp_server() {
        let dir = TempDir::new().expect("tempdir");
        let source = dir.path().join("chats.db");
        seed_sqlite_database(SeedConfig::custom(1, 2, 2), &source).expect("seed source");
        let enabled = |path: &Path| -> Vec<bool> {
            let db = rusqlite::Connection::open(path).expect("open");
            let mut rows = db
                .prepare("SELECT enabled FROM mcp_servers")
                .expect("prepare");
            rows.query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        rusqlite::Connection::open(&source)
            .and_then(|db| {
                db.execute(
                    "INSERT INTO mcp_servers (id, name, transport_json) VALUES ('a', 'a', '{}')",
                    [],
                )
            })
            .expect("insert server");

        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).expect("profile dir");
        let config = NativeLatencyHarnessConfig {
            db_path: Some(source.clone()),
            ..NativeLatencyHarnessConfig::default()
        };
        let staged = stage_database(&config, &profile).expect("stage database");
        assert_eq!(enabled(&staged), [false]);
        assert_eq!(enabled(&source), [true], "the original must stay as it is");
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
            Some(HardwareInfo::detect()),
            Some("target/release/shale".to_owned()),
            Some(DEFAULT_SEED),
            None,
            DesktopBudgets::default(),
        );
        assert!(!report.evaluation.passed);
        assert_eq!(report.evaluation.keystroke_ordered, Some(false));
        assert!(
            report
                .evaluation
                .failure_reasons
                .iter()
                .any(|r| r.contains("out of order"))
        );
    }
}
