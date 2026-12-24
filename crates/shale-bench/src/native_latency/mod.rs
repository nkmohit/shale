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

mod evaluate;
mod report;
mod run;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use shale_ui::{NativeLatencyBenchConfig, NativeLatencyCapture};

use crate::budgets::DesktopBudgets;
use crate::hardware::HardwareInfo;
use crate::seed::DEFAULT_SEED;
use crate::stats::SummaryStats;

pub use evaluate::evaluate_native_latency_capture;
pub use report::{format_native_latency_json, format_native_latency_markdown};
pub use run::{
    load_and_evaluate_capture_file, run_native_latency_benchmark, run_native_latency_with_binary,
};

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
