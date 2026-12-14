//! Performance budget definitions and gate evaluation types for Shale.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::stats::SummaryStats;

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
}

const fn default_release_binary_raw_max_bytes() -> u64 {
    60_000_000
}

impl Default for CiBudgets {
    fn default() -> Self {
        Self {
            tree_load_10k_p50_ms: 25.0,
            tree_load_10k_target_ms: 10.0,
            tree_switch_d1000_p50_ms: 1.0,
            fts5_100k_p50_ms: 50.0,
            working_set_rss_max_mib: 250.0,
            arena_flush_cpu_p95_ms: 2.0,
            release_binary_max_bytes: 30_000_000,
            release_binary_raw_max_bytes: default_release_binary_raw_max_bytes(),
            knowledge_1k_p50_ms: 200.0,
        }
    }
}

/// Hardware-dependent desktop targets evaluated via `shale-bench compare` on real GPU hosts.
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
}

impl Default for DesktopBudgets {
    fn default() -> Self {
        Self {
            cold_start_p50_ms: 150.0,
            idle_tree_rss_p50_mib: 50.0,
            scroll_frame_p50_ms: 8.3,
            scroll_frame_p95_ms: 12.0,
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
}
