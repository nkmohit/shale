//! Cross-application desktop startup and full child-process tree RSS/PSS comparison harness.
//!
//! Implements `shale-bench compare --apps shale,cherry-studio,chatbox --dataset 10k --mode both --runs 20 --out compare.csv`:
//! - Discloses full host hardware, OS/kernel, CPU, RAM, GPU/display, seeded dataset metadata,
//!   OS page-cache drop status, and exact binary metadata
//! - Loads deterministic seeded corpora (`1k`, `10k`, `100k`, custom, or existing seeded path) into
//!   every run's isolated profile: Shale receives a fresh copy of the seeded SQLite database via
//!   `--db`, pre-imported third-party profiles (`--profile <app>=<dir>`) are cloned into each
//!   Electron `--user-data-dir`, and ChatGPT/portable JSON exports are staged with explicit import
//!   guidance when no pre-imported profile is provided
//! - Executes cold-cache runs (fresh seeded profile + OS page-cache drop attempt) and warm-cache
//!   runs (reused seeded profile + warm OS page cache) side-by-side or individually
//! - Measures first-frame readiness honestly via `SHALE_BENCH_READY_FILE` or throttled native window
//!   mapping checks (X11 `_NET_WM_PID`, macOS System Events, Windows `MainWindowHandle`), marking
//!   unverified timeouts explicitly as `None` / `signal=unverified-timeout` rather than fabricating a
//!   fallback timer
//! - Walks the entire child-process tree (Linux `/proc`, macOS `ps`, Windows CIM `Win32_Process`)
//!   across main, renderer, GPU, and utility processes
//! - Computes `p50` (median), `p95`, `min`, and `max`, and writes the exact 13-column CSV schema.

mod harness;
mod probes;
mod report;
mod staging;
mod targets;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::hardware::HardwareInfo;
use crate::seed::{DEFAULT_SEED, SeedPreset};
use crate::stats::SummaryStats;

pub use harness::run_comparison;
pub use probes::attempt_drop_os_page_cache;
pub use report::{format_compare_csv, format_compare_markdown};
pub use staging::build_isolated_launch_spec;
pub(crate) use staging::copy_sqlite_with_sidecars;
pub use targets::{apply_target_overrides, candidate_paths_for_platform};

/// Exact 13-column CSV header mandated for cross-application desktop comparisons.
pub const COMPARE_CSV_HEADER: &str = "timestamp_utc,os,arch,cpu,gpu,app,version,run_index,startup_ms,tree_rss_kb,tree_pss_kb,process_count,notes";

/// Seeded dataset configuration loaded into each comparison run's profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareDataset {
    /// Run against empty isolated profiles (no seeded conversations).
    None,
    /// Generate a deterministic corpus using a standard [`SeedPreset`] (`1k`, `10k`, `100k`).
    Preset(SeedPreset),
    /// Generate a deterministic corpus with a custom total message count and per-chat size.
    Custom {
        total_messages: usize,
        messages_per_conversation: usize,
    },
    /// Reuse an existing seeded SQLite file or a directory produced by `shale-bench seed --out-dir`.
    ExistingPath(PathBuf),
}

impl CompareDataset {
    /// Parses `--dataset <none|1k|10k|100k|custom:N[:PER_CHAT]|PATH>`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("--dataset value cannot be empty");
        }
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "none" | "empty" => Ok(Self::None),
            "1k" | "1000" => Ok(Self::Preset(SeedPreset::OneK)),
            "10k" | "10000" => Ok(Self::Preset(SeedPreset::TenK)),
            "100k" | "100000" => Ok(Self::Preset(SeedPreset::HundredK)),
            _ if lower.starts_with("custom:") => {
                let spec = &trimmed["custom:".len()..];
                let mut parts = spec.split(':');
                let total_str = parts.next().unwrap_or_default().trim();
                let total_messages = total_str
                    .parse::<usize>()
                    .with_context(|| format!("invalid custom dataset message count '{raw}'"))?;
                if total_messages == 0 {
                    bail!("custom dataset message count must be >= 1");
                }
                let messages_per_conversation = match parts.next() {
                    Some(per_str) => per_str
                        .trim()
                        .parse::<usize>()
                        .with_context(|| format!("invalid custom per-chat count in '{raw}'"))?
                        .max(2),
                    None => 50,
                };
                Ok(Self::Custom {
                    total_messages,
                    messages_per_conversation,
                })
            }
            _ => Ok(Self::ExistingPath(PathBuf::from(trimmed))),
        }
    }

    /// Short human-readable label for disclosure headers.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::None => "none (empty profile)".to_owned(),
            Self::Preset(p) => p.file_stem().to_owned(),
            Self::Custom {
                total_messages,
                messages_per_conversation,
            } => format!("custom ({total_messages} msgs, {messages_per_conversation}/chat)"),
            Self::ExistingPath(path) => format!("path:{}", path.display()),
        }
    }
}

/// Which cache/profile launch phases `shale-bench compare` executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareRunMode {
    /// Execute cold-cache runs followed by warm-cache runs and report them side-by-side.
    Both,
    /// Execute only cold-cache runs (fresh seeded profile + OS page-cache drop attempt).
    Cold,
    /// Execute only warm-cache runs (reused seeded profile + warm OS page cache).
    Warm,
}

impl CompareRunMode {
    /// Parses `--mode <both|cold|warm>`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "both" | "all" => Ok(Self::Both),
            "cold" => Ok(Self::Cold),
            "warm" => Ok(Self::Warm),
            other => bail!("unknown compare mode '{other}' (expected both, cold, or warm)"),
        }
    }

    /// Canonical lowercase label (`both`, `cold`, `warm`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Cold => "cold",
            Self::Warm => "warm",
        }
    }

    /// Ordered execution phases for this mode.
    #[must_use]
    pub const fn phases(&self) -> &'static [LaunchPhase] {
        match self {
            Self::Both => &[LaunchPhase::Cold, LaunchPhase::Warm],
            Self::Cold => &[LaunchPhase::Cold],
            Self::Warm => &[LaunchPhase::Warm],
        }
    }
}

/// Execution phase for a single comparison run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchPhase {
    /// Fresh seeded profile directory + OS page-cache drop attempt before launch.
    Cold,
    /// Reused seeded profile directory + warm OS page cache across launches.
    Warm,
}

impl LaunchPhase {
    /// Canonical lowercase phase label (`cold`, `warm`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
        }
    }
}

/// Policy controlling OS page-cache dropping before each cold launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheDropPolicy {
    /// Attempt to drop OS page caches; if unprivileged/unsupported, continue and report honestly.
    Auto,
    /// Never attempt OS page-cache drops (profile isolation only).
    Never,
    /// Fail immediately if OS page-cache dropping cannot be performed on this host.
    Require,
}

impl CacheDropPolicy {
    /// Parses `--drop-caches <auto|never|require>`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "never" | "off" | "false" => Ok(Self::Never),
            "require" | "strict" | "true" => Ok(Self::Require),
            other => {
                bail!("unknown --drop-caches policy '{other}' (expected auto, never, or require)")
            }
        }
    }

    /// Canonical lowercase label (`auto`, `never`, `require`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Never => "never",
            Self::Require => "require",
        }
    }
}

/// Recorded outcome of attempting to drop OS page caches before a launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheDropOutcome {
    /// Not applicable (warm-cache launch).
    NotApplicable,
    /// Disabled by [`CacheDropPolicy::Never`].
    Disabled,
    /// OS page cache was dropped using the named platform mechanism.
    Dropped(String),
    /// OS page cache could not be dropped on this host (honest reason).
    Unavailable(String),
}

impl CacheDropOutcome {
    /// Returns `true` when the OS page cache was genuinely dropped.
    #[must_use]
    pub const fn is_dropped(&self) -> bool {
        matches!(self, Self::Dropped(_))
    }

    /// Concise note tag recorded in per-run CSV rows.
    #[must_use]
    pub fn note_tag(&self) -> String {
        match self {
            Self::NotApplicable => "warm-cache".to_owned(),
            Self::Disabled => "disabled".to_owned(),
            Self::Dropped(method) => format!("dropped:{method}"),
            Self::Unavailable(_) => "unavailable".to_owned(),
        }
    }
}

/// Describes how the seeded dataset was wired into an application's benchmark profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileDatasetStatus {
    /// Empty profile (`--dataset none`).
    EmptyProfile,
    /// Seeded SQLite database copied into the run profile and passed via `--db`.
    SeededSqlite,
    /// Pre-imported application profile directory cloned into the run profile (`--profile`).
    SeededProfileDir(PathBuf),
    /// Seeded ChatGPT and portable JSON exports staged in the run profile directory and
    /// environment variables, pending one-time GUI import into a `--profile <app>=<dir>` directory.
    ExportStagedUnimported,
}

impl ProfileDatasetStatus {
    /// Concise CSV note tag.
    #[must_use]
    pub const fn note_tag(&self) -> &'static str {
        match self {
            Self::EmptyProfile => "empty-profile",
            Self::SeededSqlite => "seeded-sqlite",
            Self::SeededProfileDir(_) => "seeded-profile-dir",
            Self::ExportStagedUnimported => "export-staged-unimported",
        }
    }

    /// Short Markdown table label.
    #[must_use]
    pub const fn summary_label(&self) -> &'static str {
        match self {
            Self::EmptyProfile => "empty",
            Self::SeededSqlite => "seeded SQLite (`--db`)",
            Self::SeededProfileDir(_) => "pre-imported profile",
            Self::ExportStagedUnimported => "export staged (unimported)",
        }
    }
}

/// Target application specification for [`run_comparison`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppTargetSpec {
    pub name: String,
    pub binary_override: Option<PathBuf>,
    pub extra_args: Vec<String>,
}

impl AppTargetSpec {
    /// Parses either `"shale"` or `"helper=/path/to/binary"` from an `--apps` item.
    #[must_use]
    pub fn parse_token(token: &str) -> Self {
        if let Some((name, path)) = token.split_once('=') {
            Self {
                name: name.trim().to_owned(),
                binary_override: Some(PathBuf::from(path.trim())),
                extra_args: Vec::new(),
            }
        } else {
            Self {
                name: token.trim().to_owned(),
                binary_override: None,
                extra_args: Vec::new(),
            }
        }
    }
}

/// Configuration for `shale-bench compare`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareConfig {
    pub apps: Vec<AppTargetSpec>,
    /// Number of launches per phase per application (default: `20`).
    pub runs: usize,
    /// Idle settle wait in milliseconds before walking process-tree RSS/PSS (default: `5,000` ms).
    pub settle_ms: u64,
    /// Maximum startup readiness poll timeout in milliseconds (default: `15,000` ms).
    pub startup_timeout_ms: u64,
    /// Execution mode: `Both` (cold + warm side-by-side), `Cold` only, or `Warm` only.
    pub mode: CompareRunMode,
    /// Seeded dataset loaded into comparison profiles (default: `10k`).
    pub dataset: CompareDataset,
    /// Deterministic PRNG seed used when generating a corpus preset or custom dataset.
    pub seed: u64,
    /// OS page-cache drop policy before each cold run (default: `Auto`).
    pub cache_drop: CacheDropPolicy,
    /// Optional pre-imported profile directories keyed by app name (e.g. `cherry-studio`, `chatbox`).
    pub app_profiles: HashMap<String, PathBuf>,
    /// Fail immediately if any requested application binary is not installed on the host.
    pub strict: bool,
}

impl Default for CompareConfig {
    fn default() -> Self {
        Self {
            apps: vec![
                AppTargetSpec::parse_token("shale"),
                AppTargetSpec::parse_token("cherry-studio"),
                AppTargetSpec::parse_token("chatbox"),
            ],
            runs: 20,
            settle_ms: 5_000,
            startup_timeout_ms: 15_000,
            mode: CompareRunMode::Both,
            dataset: CompareDataset::Preset(SeedPreset::TenK),
            seed: DEFAULT_SEED,
            cache_drop: CacheDropPolicy::Auto,
            app_profiles: HashMap::new(),
            strict: false,
        }
    }
}

/// Resolved executable metadata disclosed prior to measurement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAppInfo {
    pub name: String,
    pub binary_path: PathBuf,
    pub binary_size_bytes: u64,
    pub version: String,
    pub extra_args: Vec<String>,
}

/// Raw per-run row matching [`COMPARE_CSV_HEADER`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareRunRow {
    pub timestamp_utc: String,
    pub os: String,
    pub arch: String,
    pub cpu: String,
    pub gpu: String,
    pub app: String,
    pub version: String,
    pub phase: LaunchPhase,
    pub run_index: usize,
    /// Verified first-frame startup latency in ms (`None` if no verified readiness signal arrived
    /// before `startup_timeout_ms`, never fabricated from a process-alive fallback).
    pub startup_ms: Option<f64>,
    pub tree_rss_kb: u64,
    pub tree_pss_kb: Option<u64>,
    pub process_count: usize,
    pub cache_drop: CacheDropOutcome,
    pub dataset_status: ProfileDatasetStatus,
    pub notes: String,
}

/// Aggregated statistics for a single launch phase (`Cold` or `Warm`) of one application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseComparisonStats {
    pub phase: LaunchPhase,
    pub runs: usize,
    pub verified_startup_runs: usize,
    pub cache_dropped_runs: usize,
    pub startup_ms: Option<SummaryStats>,
    pub tree_rss_kb: SummaryStats,
    pub tree_pss_kb: Option<SummaryStats>,
    pub process_count: SummaryStats,
}

/// Aggregated statistics (`p50`, `p95`, `min`, `max`) across all runs of one application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppComparisonSummary {
    pub info: ResolvedAppInfo,
    pub dataset_status: ProfileDatasetStatus,
    pub runs: usize,
    pub verified_startup_runs: usize,
    pub startup_ms: Option<SummaryStats>,
    pub tree_rss_kb: SummaryStats,
    pub tree_pss_kb: Option<SummaryStats>,
    pub process_count: SummaryStats,
    pub cold: Option<PhaseComparisonStats>,
    pub warm: Option<PhaseComparisonStats>,
}

/// Full output from [`run_comparison`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareReport {
    pub hardware: HardwareInfo,
    pub mode: CompareRunMode,
    pub dataset_label: String,
    pub dataset_conversations: Option<usize>,
    pub dataset_messages: Option<usize>,
    pub cache_drop_policy: CacheDropPolicy,
    pub cache_drop_note: String,
    pub summaries: Vec<AppComparisonSummary>,
    pub rows: Vec<CompareRunRow>,
    pub skipped_apps: Vec<(String, String)>,
}

/// Isolated launch arguments and environment overrides constructed for a single comparison run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolatedLaunchSpec {
    pub args: Vec<String>,
    pub envs: Vec<(String, PathBuf)>,
    pub ready_file: PathBuf,
    pub home_dir: PathBuf,
    pub cfg_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub user_data_dir: PathBuf,
    pub seed_export_dir: PathBuf,
    pub shale_db_path: PathBuf,
}
