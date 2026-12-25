//! Performance budget definitions and gate evaluation types for Shale.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::stats::SummaryStats;

/// Limits in ms for the `p50` and `p95` of `shale-bench knowledge-scale`: a search
/// among 10,000 or 50,000 passages with the vectors in memory, feature-hashed or
/// neural with at most 768 dimensions. CI runs these sizes.
///
/// With 50,000 passages, a busy Apple Silicon Mac needed 34 / 125 ms for 768
/// dimensions and up to 58 / 140 ms for feature-hashed vectors.
pub const KNOWLEDGE_SCALE_LIMITS_MS: (f64, f64) = (200.0, 500.0);
/// The same for neural vectors with more than 768 dimensions. The Mac above needed
/// 137 / 281 ms for 1,536.
pub const KNOWLEDGE_SCALE_LARGE_VECTOR_LIMITS_MS: (f64, f64) = (500.0, 1_000.0);

/// Deterministic CI performance budgets passable on headless CI hosts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CiBudgets {
    /// Maximum median (`p50`) latency in ms to reconstruct a 10,000-node `ConversationTree`.
    pub tree_load_10k_p50_ms: f64,
    /// Target median (`p50`) latency in ms after `O(N)` cycle validation hardening.
    pub tree_load_10k_target_ms: f64,
    /// Maximum median (`p50`) latency in ms for `switch_sibling` at depth 1,000.
    pub tree_switch_d1000_p50_ms: f64,
    /// Maximum median (`p50`) SQLite FTS5 query time in ms over 100,000 messages.
    pub fts5_100k_p50_ms: f64,
    /// Maximum `p95` SQLite FTS5 query time in ms over 100,000 messages.
    #[serde(default = "default_fts5_100k_p95_ms")]
    pub fts5_100k_p95_ms: f64,
    /// Maximum process `VmRSS` in MiB (`1 MiB = 1,024 KiB`) with 50 chats × 500 messages (25,000 messages) loaded.
    #[serde(alias = "working_set_rss_max_mb")]
    pub working_set_rss_max_mib: f64,
    /// Maximum per-flush CPU accumulator overhead in ms during 4-way 80 tok/s Arena streaming.
    pub arena_flush_cpu_p95_ms: f64,
    /// Maximum gzip-9 compressed release download size in bytes (`< 30_000_000` bytes / `< 30 MB`).
    pub release_binary_max_bytes: u64,
    /// Maximum uncompressed stripped release binary sanity cap in bytes (`< 60_000_000` bytes / `< 60 MB`).
    #[serde(default = "default_release_binary_raw_max_bytes")]
    pub release_binary_raw_max_bytes: u64,
    /// Maximum median (`p50`) hybrid BM25+vector query latency in ms over 1,000 local knowledge documents.
    pub knowledge_1k_p50_ms: f64,
    /// Maximum `p95` hybrid BM25+vector query latency in ms over 1,000 local knowledge documents.
    #[serde(default = "default_knowledge_1k_p95_ms")]
    pub knowledge_1k_p95_ms: f64,
    /// Maximum median (`p50`) time in ms to export 1,000 messages as one HTML file
    /// (`1500.0 ms` release ceiling for shared CI hosts; `60000.0 ms` debug).
    /// The goal is `DesktopBudgets::html_export_1k_p50_ms` = `500.0 ms`.
    #[serde(default = "default_html_export_1k_p50_ms")]
    pub html_export_1k_p50_ms: f64,
    /// Most times longer that the HTML export may take for twice as many messages.
    #[serde(default = "default_html_export_growth_max")]
    pub html_export_growth_max: f64,
    /// Maximum headless GPUI 10k-message scroll CPU frame time `p50` in ms
    /// (`12.0 ms` release CI proxy ceiling).
    /// Hardware desktop target is `DesktopBudgets::scroll_frame_p50_ms` = `8.3 ms` (120 FPS).
    #[serde(default = "default_scroll_10k_headless_p50_ms")]
    pub scroll_10k_headless_p50_ms: f64,
    /// Maximum headless GPUI 10k-message scroll CPU frame time `p95` in ms
    /// (`25.0 ms` release CI proxy ceiling).
    /// Hardware desktop target is `DesktopBudgets::scroll_frame_p95_ms` = `12.0 ms`.
    #[serde(default = "default_scroll_10k_headless_p95_ms")]
    pub scroll_10k_headless_p95_ms: f64,
    /// Maximum headless GPUI token-arrival-to-frame-commit `p50` in ms
    /// (`8.3 ms` release CI proxy ceiling).
    /// Hardware desktop target is `DesktopBudgets::token_to_pixels_p95_ms` = `8.3 ms` (< 1 frame at 120 Hz).
    #[serde(default = "default_token_to_pixels_p50_ms")]
    pub token_to_pixels_p50_ms: f64,
    /// Maximum headless GPUI token-arrival-to-frame-commit `p95` in ms
    /// (`16.6 ms` release CI proxy ceiling).
    /// Hardware desktop target is `DesktopBudgets::token_to_pixels_p95_ms` = `8.3 ms`.
    #[serde(default = "default_token_to_pixels_p95_ms")]
    pub token_to_pixels_p95_ms: f64,
    /// Maximum headless GPUI keystroke-to-glyph frame commit `p50` in ms
    /// (`10.0 ms` release CI proxy ceiling).
    /// Hardware desktop target is `DesktopBudgets::keystroke_to_glyph_p95_ms` = `10.0 ms`.
    #[serde(default = "default_keystroke_to_glyph_p50_ms")]
    pub keystroke_to_glyph_p50_ms: f64,
    /// Maximum headless GPUI keystroke-to-glyph frame commit `p95` in ms
    /// (`16.6 ms` release CI proxy ceiling).
    /// Hardware desktop target is `DesktopBudgets::keystroke_to_glyph_p95_ms` = `10.0 ms`.
    #[serde(default = "default_keystroke_to_glyph_p95_ms")]
    pub keystroke_to_glyph_p95_ms: f64,
    /// Maximum cold start to first frame `p50` in ms under headless Xvfb/Lavapipe software Vulkan.
    /// (Hardware desktop target is `DesktopBudgets::cold_start_p50_ms` = `150.0 ms`.)
    #[serde(default = "default_cold_start_headless_p50_ms")]
    pub cold_start_headless_p50_ms: f64,
    /// Maximum idle full process-tree RSS `p50` in MiB under headless Xvfb/Lavapipe software Vulkan.
    /// (Hardware desktop target is `DesktopBudgets::idle_tree_rss_p50_mib` = `50.0 MiB`.)
    #[serde(default = "default_idle_rss_headless_p50_mib")]
    pub idle_rss_headless_p50_mib: f64,
    /// Maximum background idle CPU utilization `p50` in percent (`%`).
    #[serde(default = "default_idle_cpu_p50_pct")]
    pub idle_cpu_p50_pct: f64,
    /// Maximum background idle CPU utilization `p95` in percent (`%`).
    #[serde(default = "default_idle_cpu_p95_pct")]
    pub idle_cpu_p95_pct: f64,
}

/// Release CI proxy ceiling for headless GPUI 10k-message scroll `p50` latency (ms).
pub const RELEASE_SCROLL_10K_HEADLESS_P50_MS: f64 = 12.0;
/// Release CI proxy ceiling for headless GPUI 10k-message scroll `p95` latency (ms).
pub const RELEASE_SCROLL_10K_HEADLESS_P95_MS: f64 = 25.0;
/// Release CI proxy ceiling for headless GPUI token-to-pixels `p50` latency (ms).
pub const RELEASE_TOKEN_TO_PIXELS_P50_MS: f64 = 8.3;
/// Release CI proxy ceiling for headless GPUI token-to-pixels `p95` latency (ms).
pub const RELEASE_TOKEN_TO_PIXELS_P95_MS: f64 = 16.6;
/// Release CI proxy ceiling for headless GPUI keystroke-to-glyph `p50` latency (ms).
pub const RELEASE_KEYSTROKE_TO_GLYPH_P50_MS: f64 = 10.0;
/// Release CI proxy ceiling for headless GPUI keystroke-to-glyph `p95` latency (ms).
pub const RELEASE_KEYSTROKE_TO_GLYPH_P95_MS: f64 = 16.6;

/// Release CI proxy ceiling for cold start to first frame `p50` latency under Xvfb/Lavapipe (ms).
///
/// Fourteen GitHub-hosted Linux runs measured `p50` between `116.9` and `173.9 ms` (median
/// `157.7 ms`). `500.0 ms` keeps ~2.9× headroom above the slowest observed `p50` while catching
/// startup regressions of ~350 ms+ (replacing the previous `2_000.0 ms` ceiling).
pub const RELEASE_COLD_START_HEADLESS_P50_MS: f64 = 500.0;
/// Release CI proxy ceiling for idle full process-tree RSS `p50` under Xvfb/Lavapipe (MiB).
///
/// Fourteen GitHub-hosted Linux runs measured `p50` between `177.4` and `190.1 MiB` (median
/// `183.0 MiB`). `220.0 MiB` keeps ~30 MiB (~16%) headroom above the highest observed `p50`
/// while catching RSS regressions of ~40 MiB+ (replacing the previous `250.0 MiB` ceiling).
pub const RELEASE_IDLE_RSS_HEADLESS_P50_MIB: f64 = 220.0;

const fn default_fts5_100k_p95_ms() -> f64 {
    100.0
}

const fn default_release_binary_raw_max_bytes() -> u64 {
    60_000_000
}

const fn default_knowledge_1k_p95_ms() -> f64 {
    250.0
}

const fn default_html_export_1k_p50_ms() -> f64 {
    if cfg!(debug_assertions) {
        60_000.0
    } else {
        1_500.0
    }
}

const fn default_html_export_growth_max() -> f64 {
    3.0
}

const fn default_scroll_10k_headless_p50_ms() -> f64 {
    RELEASE_SCROLL_10K_HEADLESS_P50_MS
}

const fn default_scroll_10k_headless_p95_ms() -> f64 {
    RELEASE_SCROLL_10K_HEADLESS_P95_MS
}

const fn default_token_to_pixels_p50_ms() -> f64 {
    RELEASE_TOKEN_TO_PIXELS_P50_MS
}

const fn default_token_to_pixels_p95_ms() -> f64 {
    RELEASE_TOKEN_TO_PIXELS_P95_MS
}

const fn default_keystroke_to_glyph_p50_ms() -> f64 {
    RELEASE_KEYSTROKE_TO_GLYPH_P50_MS
}

const fn default_keystroke_to_glyph_p95_ms() -> f64 {
    RELEASE_KEYSTROKE_TO_GLYPH_P95_MS
}

const fn default_cold_start_headless_p50_ms() -> f64 {
    RELEASE_COLD_START_HEADLESS_P50_MS
}

const fn default_idle_rss_headless_p50_mib() -> f64 {
    RELEASE_IDLE_RSS_HEADLESS_P50_MIB
}

const fn default_idle_cpu_p50_pct() -> f64 {
    2.0
}

const fn default_idle_cpu_p95_pct() -> f64 {
    5.0
}

impl Default for CiBudgets {
    fn default() -> Self {
        Self {
            tree_load_10k_p50_ms: 25.0,
            tree_load_10k_target_ms: 10.0,
            tree_switch_d1000_p50_ms: 1.0,
            fts5_100k_p50_ms: 50.0,
            fts5_100k_p95_ms: default_fts5_100k_p95_ms(),
            working_set_rss_max_mib: 250.0,
            arena_flush_cpu_p95_ms: 2.0,
            release_binary_max_bytes: 30_000_000,
            release_binary_raw_max_bytes: default_release_binary_raw_max_bytes(),
            knowledge_1k_p50_ms: 200.0,
            knowledge_1k_p95_ms: default_knowledge_1k_p95_ms(),
            html_export_1k_p50_ms: default_html_export_1k_p50_ms(),
            html_export_growth_max: default_html_export_growth_max(),
            scroll_10k_headless_p50_ms: default_scroll_10k_headless_p50_ms(),
            scroll_10k_headless_p95_ms: default_scroll_10k_headless_p95_ms(),
            token_to_pixels_p50_ms: default_token_to_pixels_p50_ms(),
            token_to_pixels_p95_ms: default_token_to_pixels_p95_ms(),
            keystroke_to_glyph_p50_ms: default_keystroke_to_glyph_p50_ms(),
            keystroke_to_glyph_p95_ms: default_keystroke_to_glyph_p95_ms(),
            cold_start_headless_p50_ms: default_cold_start_headless_p50_ms(),
            idle_rss_headless_p50_mib: default_idle_rss_headless_p50_mib(),
            idle_cpu_p50_pct: default_idle_cpu_p50_pct(),
            idle_cpu_p95_pct: default_idle_cpu_p95_pct(),
        }
    }
}

/// Default maximum post-warmup RSS growth in MiB for `shale-bench soak`.
pub const DEFAULT_SOAK_MAX_RSS_GROWTH_MIB: f64 = 15.0;
/// Default maximum post-warmup RSS growth percentage relative to warmup RSS.
pub const DEFAULT_SOAK_MAX_RSS_GROWTH_PCT: f64 = 15.0;
/// Default maximum SQLite WAL file size in MiB across sampled soak checkpoints.
pub const DEFAULT_SOAK_MAX_WAL_MIB: f64 = 16.0;

// Registry ceilings reuse the product's own caps, so a soak gate cannot drift from the
// limit the application enforces.

/// Maximum per-message citation entries cached by `ShaleUiState` during a soak run.
pub const SOAK_MAX_UI_CITATIONS: usize = shale_ui::MAX_CACHED_MESSAGE_CITATIONS;
/// Maximum finished-stream snapshots retained by the engine's stream registry.
pub const SOAK_MAX_ENGINE_TERMINAL_SNAPSHOTS: usize = shale_app::MAX_TERMINAL_SNAPSHOTS;
/// Maximum conversation trees retained by the engine's LRU tree cache.
pub const SOAK_MAX_ENGINE_CACHED_TREES: usize = shale_app::MAX_CACHED_TREES;
/// Maximum resolved provider clients: one per provider the engine soak configures.
pub const SOAK_MAX_ENGINE_PROVIDER_CLIENTS: usize = 2;
/// Maximum pooled HTTP client pairs. Both soak providers are loopback servers and share one.
pub const SOAK_MAX_ENGINE_HTTP_CLIENTS: usize = 1;
/// Maximum cached cost summaries: one per `CostPeriod` variant.
pub const SOAK_MAX_ENGINE_COST_SUMMARIES: usize = 3;
/// Maximum growth in live engine runtime tasks between the warmup anchor and the final
/// sample. A 4-column Arena run can leave four idle keep-alive connections, each of which is
/// one task; anything beyond that is a detached task that never finished.
pub const SOAK_MAX_ENGINE_TASK_GROWTH: usize = 4;

/// Hardware-dependent desktop targets evaluated via `shale-bench compare` / `ci --app-gates` on real GPU hosts.
///
/// This struct is the single source of truth for Shale's headline desktop performance budgets
/// (referenced by `AGENTS.md`, `docs/ARCHITECTURE.md`, `README.md`, and `BENCHMARKS.md`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DesktopBudgets {
    /// Cold launch to first mapped window (`p50 < 150 ms`).
    pub cold_start_p50_ms: f64,
    /// Idle full process-tree memory footprint (`p50 < 50 MiB`).
    #[serde(alias = "idle_tree_rss_p50_mb")]
    pub idle_tree_rss_p50_mib: f64,
    /// 10,000-message virtualized GPU scroll frame time (`p50 < 8.3 ms` / 120 FPS).
    pub scroll_frame_p50_ms: f64,
    /// 10,000-message virtualized GPU scroll p95 frame time (`p95 < 12.0 ms`).
    pub scroll_frame_p95_ms: f64,
    /// Token arrival to rendered pixels (`p95 < 8.3 ms` / < 1 frame at 120 Hz).
    #[serde(default = "default_desktop_token_to_pixels_p95_ms")]
    pub token_to_pixels_p95_ms: f64,
    /// Keystroke to rendered glyph (`p95 < 10.0 ms`).
    #[serde(default = "default_desktop_keystroke_to_glyph_p95_ms")]
    pub keystroke_to_glyph_p95_ms: f64,
    /// Idle CPU utilization in background (`< 1.0%` / ~0%).
    #[serde(default = "default_desktop_idle_cpu_max_pct")]
    pub idle_cpu_max_pct: f64,
    /// Export of 1,000 messages as one HTML file (`p50 < 500 ms`).
    #[serde(default = "default_desktop_html_export_1k_p50_ms")]
    pub html_export_1k_p50_ms: f64,
}

const fn default_desktop_html_export_1k_p50_ms() -> f64 {
    500.0
}

const fn default_desktop_token_to_pixels_p95_ms() -> f64 {
    8.3
}

const fn default_desktop_keystroke_to_glyph_p95_ms() -> f64 {
    10.0
}

const fn default_desktop_idle_cpu_max_pct() -> f64 {
    1.0
}

impl Default for DesktopBudgets {
    fn default() -> Self {
        Self {
            cold_start_p50_ms: 150.0,
            idle_tree_rss_p50_mib: 50.0,
            scroll_frame_p50_ms: 8.3,
            scroll_frame_p95_ms: 12.0,
            token_to_pixels_p95_ms: default_desktop_token_to_pixels_p95_ms(),
            keystroke_to_glyph_p95_ms: default_desktop_keystroke_to_glyph_p95_ms(),
            idle_cpu_max_pct: default_desktop_idle_cpu_max_pct(),
            html_export_1k_p50_ms: default_desktop_html_export_1k_p50_ms(),
        }
    }
}

/// Outcome status of an evaluated performance gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GateStatus {
    Pass,
    Fail,
    Skipped,
}

impl GateStatus {
    /// Returns `true` if this gate failed its budget check.
    #[must_use]
    pub const fn is_failure(&self) -> bool {
        matches!(self, Self::Fail)
    }
}

impl fmt::Display for GateStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pass => f.write_str("PASS"),
            Self::Fail => f.write_str("FAIL"),
            Self::Skipped => f.write_str("SKIPPED"),
        }
    }
}

/// Recorded result for a single deterministic CI benchmark gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateMeasurement {
    pub gate_id: String,
    pub title: String,
    pub workload: String,
    pub unit: String,
    pub budget_label: String,
    pub budget_limit: f64,
    pub stats: Option<SummaryStats>,
    pub status: GateStatus,
    pub notes: String,
}

impl GateMeasurement {
    /// Evaluates a latency/value budget where `observed <= limit` passes.
    #[must_use]
    pub fn evaluate_upper_bound(observed: f64, limit: f64) -> GateStatus {
        if observed.is_finite() && observed <= limit {
            GateStatus::Pass
        } else {
            GateStatus::Fail
        }
    }

    /// Evaluates both median (`p50`) and tail (`p95`) upper bounds together.
    #[must_use]
    pub fn evaluate_p50_and_p95(p50: f64, p50_limit: f64, p95: f64, p95_limit: f64) -> GateStatus {
        if p50.is_finite() && p95.is_finite() && p50 <= p50_limit && p95 <= p95_limit {
            GateStatus::Pass
        } else {
            GateStatus::Fail
        }
    }
}

/// Latency of one part of a gate's workload, such as one reply length or one kind of query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyBucket {
    pub gate_id: String,
    pub name: String,
    pub stats: SummaryStats,
    pub p50_limit_ms: f64,
    /// `None` for a bucket with too few samples for a steady `p95`.
    pub p95_limit_ms: Option<f64>,
    /// Result against the ceilings, also for a bucket that is not enforced.
    pub status: GateStatus,
    /// Whether a failure of this bucket fails its gate.
    pub enforced: bool,
}

impl LatencyBucket {
    /// Summarizes `samples_ms` and compares them with both ceilings.
    #[must_use]
    pub fn new(
        gate_id: &str,
        name: &str,
        samples_ms: &[f64],
        p50_limit_ms: f64,
        p95_limit_ms: Option<f64>,
    ) -> Self {
        let stats = SummaryStats::from_samples(samples_ms);
        let status = if stats.count == 0 {
            GateStatus::Fail
        } else {
            GateMeasurement::evaluate_p50_and_p95(
                stats.p50,
                p50_limit_ms,
                stats.p95,
                p95_limit_ms.unwrap_or(f64::INFINITY),
            )
        };
        Self {
            gate_id: gate_id.to_owned(),
            name: name.to_owned(),
            stats,
            p50_limit_ms,
            p95_limit_ms,
            status,
            enforced: true,
        }
    }

    /// Reports the bucket and its result without failing the gate.
    #[must_use]
    pub fn report_only(mut self) -> Self {
        self.enforced = false;
        self
    }

    /// Returns `true` if this bucket must fail its gate.
    #[must_use]
    pub const fn fails_gate(&self) -> bool {
        self.enforced && self.status.is_failure()
    }

    /// The result, with a note if the ceilings are exceeded but not enforced.
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        match (self.status, self.enforced) {
            (GateStatus::Pass, _) => "PASS",
            (GateStatus::Skipped, _) => "SKIPPED",
            (GateStatus::Fail, true) => "FAIL",
            (GateStatus::Fail, false) => "OVER CEILING, NOT ENFORCED",
        }
    }

    /// Share of the tighter ceiling that this bucket uses (`1.0` is exactly at the ceiling).
    fn budget_use(&self) -> f64 {
        let p95_use = self
            .p95_limit_ms
            .map_or(0.0, |limit| self.stats.p95 / limit);
        (self.stats.p50 / self.p50_limit_ms).max(p95_use)
    }
}

/// Returns the enforced bucket that is closest to its ceilings, or furthest above them.
#[must_use]
pub fn worst_bucket(buckets: &[LatencyBucket]) -> Option<&LatencyBucket> {
    buckets
        .iter()
        .filter(|bucket| bucket.enforced)
        .max_by(|a, b| a.budget_use().total_cmp(&b.budget_use()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceilings_are_the_release_values_in_every_build_profile() {
        let budgets = CiBudgets::default();
        assert_eq!(budgets.scroll_10k_headless_p50_ms, 12.0);
        assert_eq!(budgets.scroll_10k_headless_p95_ms, 25.0);
        assert_eq!(budgets.token_to_pixels_p50_ms, 8.3);
        assert_eq!(budgets.token_to_pixels_p95_ms, 16.6);
        assert_eq!(budgets.keystroke_to_glyph_p50_ms, 10.0);
        assert_eq!(budgets.keystroke_to_glyph_p95_ms, 16.6);
        assert_eq!(budgets.cold_start_headless_p50_ms, 500.0);
        assert_eq!(budgets.idle_rss_headless_p50_mib, 220.0);
    }

    #[test]
    fn the_worst_bucket_decides_by_either_percentile() {
        let steady = LatencyBucket::new("g", "steady", &[4.0; 100], 10.0, Some(20.0));
        let mut spiky_samples = vec![1.0; 90];
        spiky_samples.extend([30.0; 10]);
        let spiky = LatencyBucket::new("g", "spiky", &spiky_samples, 10.0, Some(20.0));
        assert_eq!(steady.status, GateStatus::Pass);
        assert_eq!(spiky.status, GateStatus::Fail);
        let reported =
            LatencyBucket::new("g", "reported", &[90.0; 100], 10.0, Some(20.0)).report_only();
        assert_eq!(reported.status, GateStatus::Fail);
        assert!(!reported.fails_gate() && spiky.fails_gate());
        assert_eq!(reported.status_label(), "OVER CEILING, NOT ENFORCED");
        let buckets = [steady, spiky, reported];
        assert_eq!(
            worst_bucket(&buckets).map(|bucket| bucket.name.as_str()),
            Some("spiky")
        );
        assert_eq!(
            LatencyBucket::new("g", "empty", &[], 10.0, Some(20.0)).status,
            GateStatus::Fail
        );
    }
}
