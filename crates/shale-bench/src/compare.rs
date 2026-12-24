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

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::hardware::{
    HardwareInfo, collect_proc_fs_tree_pids, parse_process_tree_pids, process_table_queries,
    sample_process_tree_memory, terminate_process_tree,
};
use crate::seed::{
    DEFAULT_SEED, SeedConfig, SeedPreset, export_chatgpt_json, export_portable_json,
    open_configured_sqlite, seed_sqlite_database,
};
use crate::stats::{SummaryStats, csv_escape};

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

/// Materialized template dataset artifacts shared (read-only) across all runs in a comparison.
struct PreparedDataset {
    _temp_workspace: Option<TempDir>,
    label: String,
    conversations: Option<usize>,
    messages: Option<usize>,
    sqlite_path: Option<PathBuf>,
    portable_json_path: Option<PathBuf>,
    chatgpt_json_path: Option<PathBuf>,
}

/// Staged dataset paths inside one profile directory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StagedProfileFiles {
    status: ProfileDatasetStatus,
    sqlite_path: Option<PathBuf>,
    portable_json_path: Option<PathBuf>,
    chatgpt_json_path: Option<PathBuf>,
}

/// Builds cross-platform isolated directories, environment variables, and app-specific profile flags
/// (`--db` for Shale, `--user-data-dir` for Electron apps) for a comparison run.
#[must_use]
pub fn build_isolated_launch_spec(
    app: &ResolvedAppInfo,
    profile_root: &Path,
    run_index: usize,
) -> IsolatedLaunchSpec {
    let home_dir = profile_root.join("home");
    let cfg_dir = profile_root.join("config");
    let data_dir = profile_root.join("data");
    let cache_dir = profile_root.join("cache");
    let user_data_dir = profile_root.join("electron-user-data");
    let seed_export_dir = profile_root.join("seed-export");
    let shale_db_path = data_dir.join("shale.db");
    let ready_file = profile_root.join(format!("ready_run_{run_index}.flag"));

    let mut args = Vec::with_capacity(app.extra_args.len() + 2);
    let lower_name = app.name.to_ascii_lowercase();

    if lower_name == "shale" {
        let has_db_arg = app
            .extra_args
            .iter()
            .any(|a| a == "--db" || a.starts_with("--db="));
        if !has_db_arg {
            args.push("--db".to_owned());
            args.push(shale_db_path.to_string_lossy().into_owned());
        }
    } else if is_electron_target(&lower_name) {
        let has_user_data_dir = app
            .extra_args
            .iter()
            .any(|a| a == "--user-data-dir" || a.starts_with("--user-data-dir="));
        if !has_user_data_dir {
            args.push(format!("--user-data-dir={}", user_data_dir.display()));
        }
    }
    args.extend(app.extra_args.iter().cloned());

    let envs = vec![
        ("HOME".to_owned(), home_dir.clone()),
        ("XDG_CONFIG_HOME".to_owned(), cfg_dir.clone()),
        ("XDG_DATA_HOME".to_owned(), data_dir.clone()),
        ("XDG_CACHE_HOME".to_owned(), cache_dir.clone()),
        ("APPDATA".to_owned(), cfg_dir.clone()),
        ("LOCALAPPDATA".to_owned(), data_dir.clone()),
        ("USERPROFILE".to_owned(), home_dir.clone()),
        ("SHALE_BENCH_READY_FILE".to_owned(), ready_file.clone()),
    ];

    IsolatedLaunchSpec {
        args,
        envs,
        ready_file,
        home_dir,
        cfg_dir,
        data_dir,
        cache_dir,
        user_data_dir,
        seed_export_dir,
        shale_db_path,
    }
}

fn is_electron_target(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "cherry-studio" | "cherrystudio" | "chatbox" | "electron" | "chatgpt" | "claude"
    )
}

fn prepare_dataset(dataset: &CompareDataset, seed: u64) -> Result<PreparedDataset> {
    match dataset {
        CompareDataset::None => Ok(PreparedDataset {
            _temp_workspace: None,
            label: dataset.label(),
            conversations: None,
            messages: None,
            sqlite_path: None,
            portable_json_path: None,
            chatgpt_json_path: None,
        }),
        CompareDataset::Preset(preset) => {
            let cfg = SeedConfig::from_preset(*preset, seed);
            generate_prepared_dataset(cfg, preset.file_stem())
        }
        CompareDataset::Custom {
            total_messages,
            messages_per_conversation,
        } => {
            let cfg = SeedConfig::custom(seed, *total_messages, *messages_per_conversation);
            generate_prepared_dataset(cfg, &format!("seed_{total_messages}"))
        }
        CompareDataset::ExistingPath(path) => {
            if !path.exists() {
                bail!(
                    "comparison dataset path '{}' does not exist",
                    path.display()
                );
            }
            if path.is_file() {
                let (conversations, messages) = validate_seeded_sqlite_file(path)?;
                let parent = path.parent();
                let chatgpt_json_path =
                    parent.and_then(|dir| find_matching_file(dir, "chatgpt_", ".json"));
                let portable_json_path = parent
                    .and_then(|dir| find_file_with_ext_excluding_prefix(dir, ".json", "chatgpt_"));
                let label = format!(
                    "{} ({conversations} chats, {messages} msgs)",
                    path.display()
                );
                Ok(PreparedDataset {
                    _temp_workspace: None,
                    label,
                    conversations: Some(conversations),
                    messages: Some(messages),
                    sqlite_path: Some(path.clone()),
                    portable_json_path,
                    chatgpt_json_path,
                })
            } else if path.is_dir() {
                let sqlite_path = find_file_with_ext_excluding_prefix(path, ".sqlite", "")
                    .or_else(|| find_file_with_ext_excluding_prefix(path, ".db", ""));
                let Some(sqlite_path) = sqlite_path else {
                    bail!(
                        "dataset directory '{}' does not contain a .sqlite or .db file",
                        path.display()
                    );
                };
                let (conversations, messages) = validate_seeded_sqlite_file(&sqlite_path)?;
                let chatgpt_json_path = find_matching_file(path, "chatgpt_", ".json");
                let portable_json_path =
                    find_file_with_ext_excluding_prefix(path, ".json", "chatgpt_");
                let label = format!(
                    "{} ({conversations} chats, {messages} msgs)",
                    path.display()
                );
                Ok(PreparedDataset {
                    _temp_workspace: None,
                    label,
                    conversations: Some(conversations),
                    messages: Some(messages),
                    sqlite_path: Some(sqlite_path),
                    portable_json_path,
                    chatgpt_json_path,
                })
            } else {
                bail!(
                    "comparison dataset path '{}' is neither a file nor a directory",
                    path.display()
                );
            }
        }
    }
}

fn generate_prepared_dataset(cfg: SeedConfig, stem: &str) -> Result<PreparedDataset> {
    let temp = TempDir::new().context("failed to create temporary seeded dataset workspace")?;
    let sqlite_path = temp.path().join(format!("{stem}.sqlite"));
    let portable_json_path = temp.path().join(format!("{stem}.json"));
    let chatgpt_json_path = temp.path().join(format!("chatgpt_{stem}.json"));

    let (convs, msgs) = seed_sqlite_database(cfg, &sqlite_path)
        .with_context(|| format!("failed to seed comparison SQLite dataset ({stem})"))?;
    // Flush WAL frames into the primary database file so per-run copies are self-contained.
    if let Ok(conn) = open_configured_sqlite(&sqlite_path) {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    let _ = export_portable_json(cfg, &portable_json_path)
        .with_context(|| format!("failed to export comparison portable JSON ({stem})"))?;
    let _ = export_chatgpt_json(cfg, &chatgpt_json_path)
        .with_context(|| format!("failed to export comparison ChatGPT JSON ({stem})"))?;

    Ok(PreparedDataset {
        _temp_workspace: Some(temp),
        label: format!("{stem} ({convs} chats, {msgs} msgs)"),
        conversations: Some(convs),
        messages: Some(msgs),
        sqlite_path: Some(sqlite_path),
        portable_json_path: Some(portable_json_path),
        chatgpt_json_path: Some(chatgpt_json_path),
    })
}

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

fn has_sqlite_header(path: &Path) -> Result<bool> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("failed to open comparison dataset '{}'", path.display()))?;
    let mut header = [0u8; 16];
    let bytes_read = file.read(&mut header).with_context(|| {
        format!(
            "failed to read SQLite header from comparison dataset '{}'",
            path.display()
        )
    })?;
    Ok(bytes_read == SQLITE_HEADER_MAGIC.len() && &header == SQLITE_HEADER_MAGIC)
}

fn validate_seeded_sqlite_file(path: &Path) -> Result<(usize, usize)> {
    if !has_sqlite_header(path)? {
        bail!(
            "comparison dataset '{}' is not a valid SQLite 3 database (missing SQLite header); pass a seeded .sqlite/.db file or a seed output directory rather than a JSON export or arbitrary file",
            path.display()
        );
    }
    let (conversations, messages) = inspect_sqlite_counts(path);
    match (conversations, messages) {
        (Some(convs), Some(msgs)) => Ok((convs, msgs)),
        _ => bail!(
            "comparison dataset '{}' is not a valid seeded Shale SQLite database (missing required 'conversations' and/or 'messages' tables)",
            path.display()
        ),
    }
}

fn inspect_sqlite_counts(path: &Path) -> (Option<usize>, Option<usize>) {
    if !has_sqlite_header(path).unwrap_or(false) {
        return (None, None);
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return (None, None);
    };
    let convs = conn
        .query_row("SELECT COUNT(*) FROM conversations;", [], |r| {
            r.get::<_, i64>(0)
        })
        .ok()
        .and_then(|v| usize::try_from(v).ok());
    let msgs = conn
        .query_row("SELECT COUNT(*) FROM messages;", [], |r| r.get::<_, i64>(0))
        .ok()
        .and_then(|v| usize::try_from(v).ok());
    (convs, msgs)
}

fn find_matching_file(dir: &Path, prefix: &str, suffix: &str) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with(prefix) && name.ends_with(suffix))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn find_file_with_ext_excluding_prefix(
    dir: &Path,
    suffix: &str,
    excluded_prefix: &str,
) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        name.ends_with(suffix)
                            && (excluded_prefix.is_empty() || !name.starts_with(excluded_prefix))
                    })
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn copy_sqlite_with_sidecars(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dst).with_context(|| {
        format!(
            "failed copying SQLite database {} to {}",
            src.display(),
            dst.display()
        )
    })?;
    for suffix in ["-wal", "-shm"] {
        let src_sidecar = append_path_suffix(src, suffix);
        let dst_sidecar = append_path_suffix(dst, suffix);
        if src_sidecar.is_file() {
            fs::copy(&src_sidecar, &dst_sidecar).with_context(|| {
                format!(
                    "failed copying SQLite sidecar {} to {}",
                    src_sidecar.display(),
                    dst_sidecar.display()
                )
            })?;
        } else {
            let _ = fs::remove_file(&dst_sidecar);
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)
        .with_context(|| format!("failed creating destination directory {}", dst.display()))?;
    for entry in fs::read_dir(src)
        .with_context(|| format!("failed reading profile directory {}", src.display()))?
    {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "failed copying profile file {} to {}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn find_app_profile_override<'a>(
    app_profiles: &'a HashMap<String, PathBuf>,
    app_name: &str,
) -> Option<&'a PathBuf> {
    app_profiles
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(app_name))
        .map(|(_, v)| v)
}

fn ensure_profile_dirs(launch: &IsolatedLaunchSpec) {
    let _ = fs::create_dir_all(&launch.home_dir);
    let _ = fs::create_dir_all(launch.home_dir.join("Library").join("Application Support"));
    let _ = fs::create_dir_all(launch.home_dir.join("Library").join("Caches"));
    let _ = fs::create_dir_all(&launch.cfg_dir);
    let _ = fs::create_dir_all(&launch.data_dir);
    let _ = fs::create_dir_all(&launch.cache_dir);
    let _ = fs::create_dir_all(&launch.user_data_dir);
    let _ = fs::create_dir_all(&launch.seed_export_dir);
}

fn stage_profile_dataset(
    app: &ResolvedAppInfo,
    launch: &IsolatedLaunchSpec,
    prepared: &PreparedDataset,
    app_profiles: &HashMap<String, PathBuf>,
) -> Result<StagedProfileFiles> {
    ensure_profile_dirs(launch);

    let lower_name = app.name.to_ascii_lowercase();
    let mut staged_sqlite = None;
    let mut staged_portable = None;
    let mut staged_chatgpt = None;

    if let Some(src_sqlite) = &prepared.sqlite_path {
        if lower_name == "shale" {
            copy_sqlite_with_sidecars(src_sqlite, &launch.shale_db_path)?;
            staged_sqlite = Some(launch.shale_db_path.clone());
        } else {
            let export_sqlite = launch.seed_export_dir.join("dataset.sqlite");
            copy_sqlite_with_sidecars(src_sqlite, &export_sqlite)?;
            staged_sqlite = Some(export_sqlite);
        }
    }
    if let Some(src_portable) = &prepared.portable_json_path {
        let dst = launch.seed_export_dir.join("shale_corpus.json");
        fs::copy(src_portable, &dst).with_context(|| {
            format!(
                "failed staging portable dataset JSON {} to {}",
                src_portable.display(),
                dst.display()
            )
        })?;
        staged_portable = Some(dst);
    }
    if let Some(src_chatgpt) = &prepared.chatgpt_json_path {
        let dst = launch.seed_export_dir.join("chatgpt_conversations.json");
        fs::copy(src_chatgpt, &dst).with_context(|| {
            format!(
                "failed staging ChatGPT dataset JSON {} to {}",
                src_chatgpt.display(),
                dst.display()
            )
        })?;
        staged_chatgpt = Some(dst);
    }

    if let Some(profile_src) = find_app_profile_override(app_profiles, &app.name) {
        if !profile_src.is_dir() {
            bail!(
                "pre-imported profile for '{}' at '{}' is not an existing directory",
                app.name,
                profile_src.display()
            );
        }
        let target_dir = if is_electron_target(&lower_name) {
            &launch.user_data_dir
        } else {
            &launch.data_dir
        };
        copy_dir_recursive(profile_src, target_dir)?;
        return Ok(StagedProfileFiles {
            status: ProfileDatasetStatus::SeededProfileDir(profile_src.clone()),
            sqlite_path: staged_sqlite,
            portable_json_path: staged_portable,
            chatgpt_json_path: staged_chatgpt,
        });
    }

    let status = if prepared.sqlite_path.is_none()
        && prepared.portable_json_path.is_none()
        && prepared.chatgpt_json_path.is_none()
    {
        ProfileDatasetStatus::EmptyProfile
    } else if lower_name == "shale" && staged_sqlite.is_some() {
        ProfileDatasetStatus::SeededSqlite
    } else {
        ProfileDatasetStatus::ExportStagedUnimported
    };

    Ok(StagedProfileFiles {
        status,
        sqlite_path: staged_sqlite,
        portable_json_path: staged_portable,
        chatgpt_json_path: staged_chatgpt,
    })
}

/// Attempts to drop OS page caches prior to a cold-cache launch according to `policy`.
///
/// Never prompts interactively for credentials. Under [`CacheDropPolicy::Auto`], returns
/// [`CacheDropOutcome::Unavailable`] with an honest explanation when the current user lacks
/// privileges or the platform has no built-in CLI purge tool.
pub fn attempt_drop_os_page_cache(policy: CacheDropPolicy) -> Result<CacheDropOutcome> {
    if policy == CacheDropPolicy::Never {
        return Ok(CacheDropOutcome::Disabled);
    }

    let outcome = drop_os_page_cache_platform();
    if policy == CacheDropPolicy::Require
        && let CacheDropOutcome::Unavailable(ref reason) = outcome
    {
        bail!("OS page-cache drop is required (--drop-caches require) but unavailable: {reason}");
    }
    Ok(outcome)
}

#[cfg(target_os = "linux")]
fn drop_os_page_cache_platform() -> CacheDropOutcome {
    let _ = Command::new("sync")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if fs::write("/proc/sys/vm/drop_caches", b"3\n").is_ok() {
        return CacheDropOutcome::Dropped("linux-drop-caches".to_owned());
    }

    if let Ok(status) = Command::new("sudo")
        .args([
            "-n",
            "sh",
            "-c",
            "sync && echo 3 > /proc/sys/vm/drop_caches",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        && status.success()
    {
        return CacheDropOutcome::Dropped("linux-sudo-drop-caches".to_owned());
    }

    CacheDropOutcome::Unavailable(
        "requires root or passwordless sudo for /proc/sys/vm/drop_caches".to_owned(),
    )
}

#[cfg(target_os = "macos")]
fn drop_os_page_cache_platform() -> CacheDropOutcome {
    if let Ok(status) = Command::new("purge")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        && status.success()
    {
        return CacheDropOutcome::Dropped("macos-purge".to_owned());
    }

    if let Ok(status) = Command::new("sudo")
        .args(["-n", "purge"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        && status.success()
    {
        return CacheDropOutcome::Dropped("macos-sudo-purge".to_owned());
    }

    CacheDropOutcome::Unavailable("requires root or passwordless sudo for macOS purge".to_owned())
}

#[cfg(target_os = "windows")]
fn drop_os_page_cache_platform() -> CacheDropOutcome {
    CacheDropOutcome::Unavailable(
        "Windows standby list purge requires elevated Sysinternals RAMMap (-Et)".to_owned(),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn drop_os_page_cache_platform() -> CacheDropOutcome {
    CacheDropOutcome::Unavailable("OS page-cache drop is not supported on this platform".to_owned())
}

/// Executes the multi-run cross-application comparison protocol.
pub fn run_comparison(config: &CompareConfig) -> Result<CompareReport> {
    if config.runs == 0 {
        bail!("comparison run count must be >= 1");
    }

    let hardware = HardwareInfo::detect();
    let mut resolved_apps = Vec::new();
    let mut skipped_apps = Vec::new();

    for spec in &config.apps {
        match resolve_app_binary(spec) {
            Some(info) => resolved_apps.push(info),
            None => {
                let reason = format!(
                    "binary not found on host (override with --bin {}=/path/to/binary)",
                    spec.name
                );
                if config.strict {
                    bail!("cannot benchmark '{}': {reason}", spec.name);
                }
                skipped_apps.push((spec.name.clone(), reason));
            }
        }
    }

    let prepared = prepare_dataset(&config.dataset, config.seed)?;
    let phases = config.mode.phases();
    let mut rows = Vec::with_capacity(resolved_apps.len() * phases.len() * config.runs);
    let mut summaries = Vec::with_capacity(resolved_apps.len());

    let mut total_cold_runs = 0usize;
    let mut total_cache_dropped_runs = 0usize;
    let mut first_unavailable_reason: Option<String> = None;

    for app_info in resolved_apps {
        let mut all_startup_samples = Vec::with_capacity(phases.len() * config.runs);
        let mut all_rss_samples = Vec::with_capacity(phases.len() * config.runs);
        let mut all_pss_samples = Vec::with_capacity(phases.len() * config.runs);
        let mut all_proc_samples = Vec::with_capacity(phases.len() * config.runs);

        let mut cold_summary: Option<PhaseComparisonStats> = None;
        let mut warm_summary: Option<PhaseComparisonStats> = None;
        let mut app_dataset_status = ProfileDatasetStatus::EmptyProfile;

        for &phase in phases {
            let shared_warm_dir = if phase == LaunchPhase::Warm {
                Some(TempDir::new().context("failed to create warm profile directory")?)
            } else {
                None
            };

            let mut warm_staged: Option<StagedProfileFiles> = None;
            if let Some(ref warm_dir) = shared_warm_dir {
                let init_launch = build_isolated_launch_spec(&app_info, warm_dir.path(), 0);
                warm_staged = Some(stage_profile_dataset(
                    &app_info,
                    &init_launch,
                    &prepared,
                    &config.app_profiles,
                )?);
            }

            let mut phase_startup = Vec::with_capacity(config.runs);
            let mut phase_rss = Vec::with_capacity(config.runs);
            let mut phase_pss = Vec::with_capacity(config.runs);
            let mut phase_proc = Vec::with_capacity(config.runs);
            let mut phase_cache_dropped = 0usize;

            for run_idx in 1..=config.runs {
                let cold_dir = if phase == LaunchPhase::Cold {
                    Some(
                        TempDir::new()
                            .context("failed to create isolated cold profile directory")?,
                    )
                } else {
                    None
                };

                let fallback_temp = std::env::temp_dir();
                let profile_root = match (&shared_warm_dir, &cold_dir) {
                    (Some(w), _) => w.path(),
                    (_, Some(c)) => c.path(),
                    _ => fallback_temp.as_path(),
                };

                let launch = build_isolated_launch_spec(&app_info, profile_root, run_idx);
                let staged = match (&warm_staged, phase) {
                    (Some(existing), LaunchPhase::Warm) => existing.clone(),
                    _ => {
                        stage_profile_dataset(&app_info, &launch, &prepared, &config.app_profiles)?
                    }
                };
                app_dataset_status = staged.status.clone();

                let cache_drop = if phase == LaunchPhase::Cold {
                    total_cold_runs += 1;
                    let outcome = attempt_drop_os_page_cache(config.cache_drop)?;
                    if outcome.is_dropped() {
                        phase_cache_dropped += 1;
                        total_cache_dropped_runs += 1;
                    } else if let CacheDropOutcome::Unavailable(ref reason) = outcome
                        && first_unavailable_reason.is_none()
                    {
                        first_unavailable_reason = Some(reason.clone());
                    }
                    outcome
                } else {
                    CacheDropOutcome::NotApplicable
                };

                let row = execute_single_app_run(
                    &hardware,
                    &app_info,
                    phase,
                    run_idx,
                    &launch,
                    &staged,
                    cache_drop,
                    config.settle_ms,
                    config.startup_timeout_ms,
                )?;

                if let Some(ms) = row.startup_ms {
                    phase_startup.push(ms);
                    all_startup_samples.push(ms);
                }
                phase_rss.push(row.tree_rss_kb as f64);
                all_rss_samples.push(row.tree_rss_kb as f64);
                if let Some(pss) = row.tree_pss_kb {
                    phase_pss.push(pss as f64);
                    all_pss_samples.push(pss as f64);
                }
                phase_proc.push(row.process_count as f64);
                all_proc_samples.push(row.process_count as f64);
                rows.push(row);
            }

            let stats = PhaseComparisonStats {
                phase,
                runs: config.runs,
                verified_startup_runs: phase_startup.len(),
                cache_dropped_runs: phase_cache_dropped,
                startup_ms: (!phase_startup.is_empty())
                    .then(|| SummaryStats::from_samples(&phase_startup)),
                tree_rss_kb: SummaryStats::from_samples(&phase_rss),
                tree_pss_kb: (!phase_pss.is_empty())
                    .then(|| SummaryStats::from_samples(&phase_pss)),
                process_count: SummaryStats::from_samples(&phase_proc),
            };
            match phase {
                LaunchPhase::Cold => cold_summary = Some(stats),
                LaunchPhase::Warm => warm_summary = Some(stats),
            }
        }

        let startup_stats = (!all_startup_samples.is_empty())
            .then(|| SummaryStats::from_samples(&all_startup_samples));
        let tree_pss_stats =
            (!all_pss_samples.is_empty()).then(|| SummaryStats::from_samples(&all_pss_samples));

        summaries.push(AppComparisonSummary {
            info: app_info,
            dataset_status: app_dataset_status,
            runs: phases.len() * config.runs,
            verified_startup_runs: all_startup_samples.len(),
            startup_ms: startup_stats,
            tree_rss_kb: SummaryStats::from_samples(&all_rss_samples),
            tree_pss_kb: tree_pss_stats,
            process_count: SummaryStats::from_samples(&all_proc_samples),
            cold: cold_summary,
            warm: warm_summary,
        });
    }

    let cache_drop_note = if total_cold_runs == 0 {
        "warm-only mode (page cache kept warm)".to_owned()
    } else if config.cache_drop == CacheDropPolicy::Never {
        "disabled (--drop-caches never; fresh isolated profile only)".to_owned()
    } else if total_cache_dropped_runs == total_cold_runs {
        format!("dropped before all {total_cold_runs}/{total_cold_runs} cold runs")
    } else if total_cache_dropped_runs > 0 {
        format!(
            "dropped before {total_cache_dropped_runs}/{total_cold_runs} cold runs ({})",
            first_unavailable_reason
                .as_deref()
                .unwrap_or("partial host support")
        )
    } else {
        format!(
            "not dropped (0/{total_cold_runs} cold runs: {})",
            first_unavailable_reason
                .as_deref()
                .unwrap_or("unavailable on host")
        )
    };

    Ok(CompareReport {
        hardware,
        mode: config.mode,
        dataset_label: prepared.label,
        dataset_conversations: prepared.conversations,
        dataset_messages: prepared.messages,
        cache_drop_policy: config.cache_drop,
        cache_drop_note,
        summaries,
        rows,
        skipped_apps,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowProbeOutcome {
    Mapped(&'static str),
    NotMapped,
    Unavailable,
    TimedOut,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct StartupWaitResult {
    startup_ms: Option<f64>,
    readiness_signal: &'static str,
}

#[derive(Debug)]
enum TimedCommandOutcome {
    Completed { status: ExitStatus, stdout: Vec<u8> },
    NotFound,
    TimedOut,
    Aborted,
    SpawnFailed,
}

#[allow(clippy::too_many_arguments)]
fn execute_single_app_run(
    hardware: &HardwareInfo,
    app: &ResolvedAppInfo,
    phase: LaunchPhase,
    run_index: usize,
    launch: &IsolatedLaunchSpec,
    staged: &StagedProfileFiles,
    cache_drop: CacheDropOutcome,
    settle_ms: u64,
    startup_timeout_ms: u64,
) -> Result<CompareRunRow> {
    ensure_profile_dirs(launch);
    let _ = fs::remove_file(&launch.ready_file);

    let mut cmd = Command::new(&app.binary_path);
    cmd.args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in &launch.envs {
        cmd.env(key, value);
    }
    cmd.env("SHALE_BENCH_PHASE", phase.as_str());
    if let Some(ref sqlite) = staged.sqlite_path {
        cmd.env("SHALE_BENCH_DATASET_SQLITE", sqlite);
    }
    if let Some(ref portable) = staged.portable_json_path {
        cmd.env("SHALE_BENCH_DATASET_JSON", portable);
    }
    if let Some(ref chatgpt) = staged.chatgpt_json_path {
        cmd.env("SHALE_BENCH_DATASET_CHATGPT_JSON", chatgpt);
    }

    let timestamp_utc = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let t0 = Instant::now();
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn '{}' ({})",
            app.name,
            app.binary_path.display()
        )
    })?;
    let root_pid = child.id();

    let timeout = Duration::from_millis(startup_timeout_ms.max(20));
    let ready_only = ready_file_expected(&app.name, &app.extra_args);
    let window_probe_interval = if cfg!(target_os = "windows") {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(25)
    };
    let window_probe_enabled = !ready_only && native_window_probe_possible();

    let StartupWaitResult {
        startup_ms,
        readiness_signal,
    } = wait_for_startup_readiness(
        app,
        phase,
        run_index,
        &mut child,
        &launch.ready_file,
        t0,
        timeout,
        window_probe_enabled,
        window_probe_interval,
        check_native_window_mapped,
    )?;

    // Wait for idle settle so child/renderer/GPU helper processes reach steady-state RSS.
    if settle_ms > 0 {
        let settle_deadline = Instant::now() + Duration::from_millis(settle_ms);
        while Instant::now() < settle_deadline {
            if let Some(status) = child.try_wait()? {
                bail!(
                    "application '{}' exited during {} settle window on run {} with status {}",
                    app.name,
                    phase.as_str(),
                    run_index,
                    status
                );
            }
            let remaining = settle_deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }

    let tree_mem = sample_process_tree_memory(root_pid);

    // Tear down entire child-process tree cleanly before next iteration.
    terminate_process_tree(root_pid);
    let _ = child.kill();
    let _ = child.wait();

    // Chromium/Electron leaves Singleton* symlinks behind after SIGKILL; clear them
    // so subsequent warm-cache runs reusing `--user-data-dir` do not abort on startup.
    for lock_name in ["SingletonLock", "SingletonCookie", "SingletonSocket"] {
        let _ = fs::remove_file(launch.user_data_dir.join(lock_name));
    }

    let notes = format!(
        "phase={}; cache_drop={}; dataset={}; signal={readiness_signal}; bin={}",
        phase.as_str(),
        cache_drop.note_tag(),
        staged.status.note_tag(),
        app.binary_path.display()
    );

    Ok(CompareRunRow {
        timestamp_utc,
        os: format!("{} ({})", hardware.os, hardware.kernel),
        arch: hardware.arch.clone(),
        cpu: hardware.cpu_summary(),
        gpu: hardware.gpu_and_display.clone(),
        app: app.name.clone(),
        version: app.version.clone(),
        phase,
        run_index,
        startup_ms,
        tree_rss_kb: tree_mem.tree_rss_kb,
        tree_pss_kb: tree_mem.tree_pss_kb,
        process_count: tree_mem.process_count,
        cache_drop,
        dataset_status: staged.status.clone(),
        notes,
    })
}

#[allow(clippy::too_many_arguments)]
fn wait_for_startup_readiness<F>(
    app: &ResolvedAppInfo,
    phase: LaunchPhase,
    run_index: usize,
    child: &mut Child,
    ready_file: &Path,
    t0: Instant,
    timeout: Duration,
    mut window_probe_enabled: bool,
    window_probe_interval: Duration,
    mut probe_window: F,
) -> Result<StartupWaitResult>
where
    F: FnMut(u32, Instant, &mut dyn FnMut() -> bool) -> WindowProbeOutcome,
{
    let root_pid = child.id();
    let deadline = t0 + timeout;
    let mut next_window_probe = t0 + window_probe_interval;

    let mut startup_ms: Option<f64> = None;
    let mut readiness_signal = "unverified-timeout";

    while Instant::now() < deadline {
        // Fast syscall-only check: zero subprocess spawning while polling SHALE_BENCH_READY_FILE.
        if ready_file.exists() {
            startup_ms = Some(t0.elapsed().as_secs_f64() * 1_000.0);
            readiness_signal = "ready-file-signal";
            break;
        }

        if let Some(status) = child
            .try_wait()
            .context("failed polling child process status")?
        {
            bail!(
                "application '{}' exited prematurely during {} startup on run {} with status {}",
                app.name,
                phase.as_str(),
                run_index,
                status
            );
        }

        let now = Instant::now();
        if window_probe_enabled && now >= next_window_probe && now < deadline {
            let mut premature_exit: Option<ExitStatus> = None;
            let mut poll_error: Option<std::io::Error> = None;
            let outcome = {
                let mut should_abort = || {
                    if ready_file.exists() {
                        return true;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            premature_exit = Some(status);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            poll_error = Some(err);
                            true
                        }
                    }
                };
                probe_window(root_pid, deadline, &mut should_abort)
            };

            if let Some(err) = poll_error {
                return Err(err).context("failed polling child process status");
            }
            if let Some(status) = premature_exit {
                bail!(
                    "application '{}' exited prematurely during {} startup on run {} with status {}",
                    app.name,
                    phase.as_str(),
                    run_index,
                    status
                );
            }
            if ready_file.exists() {
                startup_ms = Some(t0.elapsed().as_secs_f64() * 1_000.0);
                readiness_signal = "ready-file-signal";
                break;
            }

            match outcome {
                WindowProbeOutcome::Mapped(signal) => {
                    startup_ms = Some(t0.elapsed().as_secs_f64() * 1_000.0);
                    readiness_signal = signal;
                    break;
                }
                WindowProbeOutcome::NotMapped => {
                    next_window_probe = Instant::now() + window_probe_interval;
                }
                WindowProbeOutcome::Unavailable => {
                    window_probe_enabled = false;
                }
                WindowProbeOutcome::TimedOut => {
                    break;
                }
                WindowProbeOutcome::Aborted => {}
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(2)));
    }

    Ok(StartupWaitResult {
        startup_ms,
        readiness_signal,
    })
}

/// Runs a probe helper subprocess bounded to `deadline`, killing and synchronously reaping
/// the child process immediately if `deadline` expires or `should_abort()` returns `true`.
///
/// Stdout is captured through an anonymous temporary file rather than a fixed-size OS pipe
/// so large probe output cannot deadlock while waiting, and reading/cleanup never blocks on
/// lingering inherited pipe descriptors.
fn run_command_with_deadline(
    cmd: &mut Command,
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> TimedCommandOutcome {
    if should_abort() {
        return TimedCommandOutcome::Aborted;
    }
    if Instant::now() >= deadline {
        return TimedCommandOutcome::TimedOut;
    }

    let Ok(mut stdout_file) = tempfile::tempfile() else {
        return TimedCommandOutcome::SpawnFailed;
    };
    let Ok(child_stdout) = stdout_file.try_clone() else {
        return TimedCommandOutcome::SpawnFailed;
    };

    let child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(child_stdout))
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => return TimedCommandOutcome::NotFound,
        Err(_) => return TimedCommandOutcome::SpawnFailed,
    };

    struct ChildReaper(Option<Child>);
    impl ChildReaper {
        fn reap(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    impl Drop for ChildReaper {
        fn drop(&mut self) {
            self.reap();
        }
    }

    let mut guard = ChildReaper(Some(child));

    loop {
        let Some(child) = guard.0.as_mut() else {
            return TimedCommandOutcome::SpawnFailed;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                guard.0 = None;
                let mut stdout = Vec::new();
                if stdout_file.seek(SeekFrom::Start(0)).is_ok() {
                    let _ = stdout_file.read_to_end(&mut stdout);
                }
                return TimedCommandOutcome::Completed { status, stdout };
            }
            Ok(None) => {}
            Err(_) => {
                guard.reap();
                return TimedCommandOutcome::SpawnFailed;
            }
        }

        if should_abort() {
            guard.reap();
            return TimedCommandOutcome::Aborted;
        }

        let now = Instant::now();
        if now >= deadline {
            guard.reap();
            return TimedCommandOutcome::TimedOut;
        }

        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(Duration::from_millis(2)));
    }
}

fn ready_file_expected(app_name: &str, extra_args: &[String]) -> bool {
    app_name.eq_ignore_ascii_case("shale")
        || extra_args
            .iter()
            .any(|a| a.contains("SHALE_BENCH_READY_FILE"))
}

fn native_window_probe_possible() -> bool {
    if cfg!(target_os = "macos") || cfg!(target_os = "windows") {
        true
    } else {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
    }
}

fn check_native_window_mapped(
    root_pid: u32,
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> WindowProbeOutcome {
    let pids = match collect_window_probe_pids(root_pid, deadline, should_abort) {
        Ok(pids) => pids,
        Err(interrupted) => return interrupted,
    };
    #[cfg(target_os = "macos")]
    {
        check_macos_window_mapped(&pids, deadline, should_abort)
    }
    #[cfg(target_os = "windows")]
    {
        check_windows_hwnd_mapped(&pids, deadline, should_abort)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        check_x11_window_mapped(&pids, deadline, should_abort)
    }
}

/// Collects the PIDs whose windows count as the target's, within the same startup deadline as
/// the window probe itself. `Err` carries the outcome to report when the lookup was cut short.
fn collect_window_probe_pids(
    root_pid: u32,
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> std::result::Result<Vec<u32>, WindowProbeOutcome> {
    if let Some(pids) = collect_proc_fs_tree_pids(root_pid) {
        return Ok(pids);
    }
    query_process_tree_pids(root_pid, process_table_queries(), deadline, should_abort)
}

/// Runs `queries` in order until one prints a process table, falling back to `root_pid` alone
/// when none does.
fn query_process_tree_pids(
    root_pid: u32,
    queries: Vec<Command>,
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> std::result::Result<Vec<u32>, WindowProbeOutcome> {
    for mut query in queries {
        match run_command_with_deadline(&mut query, deadline, should_abort) {
            TimedCommandOutcome::Completed { status, stdout } if status.success() => {
                let table = String::from_utf8_lossy(&stdout);
                if !table.trim().is_empty() {
                    return Ok(parse_process_tree_pids(root_pid, &table));
                }
            }
            TimedCommandOutcome::Completed { .. }
            | TimedCommandOutcome::NotFound
            | TimedCommandOutcome::SpawnFailed => {}
            TimedCommandOutcome::TimedOut => return Err(WindowProbeOutcome::TimedOut),
            TimedCommandOutcome::Aborted => return Err(WindowProbeOutcome::Aborted),
        }
    }
    Ok(vec![root_pid])
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn check_x11_window_mapped(
    pids: &[u32],
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> WindowProbeOutcome {
    if std::env::var_os("DISPLAY").is_none() || pids.is_empty() {
        return WindowProbeOutcome::Unavailable;
    }
    let mut root_cmd = Command::new("xprop");
    root_cmd.args(["-root", "_NET_CLIENT_LIST"]);
    let xprop_available = match run_command_with_deadline(&mut root_cmd, deadline, should_abort) {
        TimedCommandOutcome::Completed { status, stdout } if status.success() => {
            let listing = String::from_utf8_lossy(&stdout);
            if let Some((_, ids_part)) = listing.split_once('#') {
                for win_id in ids_part.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let mut win_cmd = Command::new("xprop");
                    win_cmd.args(["-id", win_id, "_NET_WM_PID"]);
                    let (win_status, win_stdout) =
                        match run_command_with_deadline(&mut win_cmd, deadline, should_abort) {
                            TimedCommandOutcome::Completed { status, stdout } => (status, stdout),
                            TimedCommandOutcome::TimedOut => return WindowProbeOutcome::TimedOut,
                            TimedCommandOutcome::Aborted => return WindowProbeOutcome::Aborted,
                            TimedCommandOutcome::NotFound | TimedCommandOutcome::SpawnFailed => {
                                continue;
                            }
                        };
                    if !win_status.success() {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&win_stdout);
                    if let Some((_, pid_str)) = text.split_once('=')
                        && let Ok(win_pid) = pid_str.trim().parse::<u32>()
                        && pids.contains(&win_pid)
                    {
                        return WindowProbeOutcome::Mapped("x11-window-mapped");
                    }
                }
            }
            true
        }
        TimedCommandOutcome::Completed { .. } | TimedCommandOutcome::SpawnFailed => true,
        TimedCommandOutcome::NotFound => false,
        TimedCommandOutcome::TimedOut => return WindowProbeOutcome::TimedOut,
        TimedCommandOutcome::Aborted => return WindowProbeOutcome::Aborted,
    };

    // Fallback for bare Xvfb sessions (no EWMH window manager populating _NET_CLIENT_LIST)
    // or environments without x11-utils (`xprop`): probe visible windows via `xdotool`.
    let mut xdotool_available = false;
    for &pid in pids {
        let mut xdotool_cmd = Command::new("xdotool");
        xdotool_cmd.args(["search", "--onlyvisible", "--pid", &pid.to_string()]);
        match run_command_with_deadline(&mut xdotool_cmd, deadline, should_abort) {
            TimedCommandOutcome::Completed { status, stdout } => {
                xdotool_available = true;
                if status.success() && !String::from_utf8_lossy(&stdout).trim().is_empty() {
                    return WindowProbeOutcome::Mapped("x11-window-mapped");
                }
            }
            TimedCommandOutcome::NotFound => break,
            TimedCommandOutcome::TimedOut => return WindowProbeOutcome::TimedOut,
            TimedCommandOutcome::Aborted => return WindowProbeOutcome::Aborted,
            TimedCommandOutcome::SpawnFailed => {
                xdotool_available = true;
            }
        }
    }

    if xprop_available || xdotool_available {
        WindowProbeOutcome::NotMapped
    } else {
        WindowProbeOutcome::Unavailable
    }
}

#[cfg(any(target_os = "macos", test))]
const MACOS_WINDOW_PROBE_SCRIPT: &str = "tell application \"System Events\" to get unix id of (every process whose (count of windows) > 0)";

#[cfg(any(target_os = "macos", test))]
fn macos_window_probe_command() -> Command {
    let mut cmd = Command::new("osascript");
    cmd.args(["-e", MACOS_WINDOW_PROBE_SCRIPT]);
    cmd
}

#[cfg(target_os = "macos")]
fn check_macos_window_mapped(
    pids: &[u32],
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> WindowProbeOutcome {
    let mut cmd = macos_window_probe_command();
    check_macos_window_mapped_with_command(&mut cmd, pids, deadline, should_abort)
}

#[cfg(any(target_os = "macos", test))]
fn check_macos_window_mapped_with_command(
    cmd: &mut Command,
    pids: &[u32],
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> WindowProbeOutcome {
    if pids.is_empty() {
        return WindowProbeOutcome::NotMapped;
    }
    match run_command_with_deadline(cmd, deadline, should_abort) {
        TimedCommandOutcome::Completed { status, stdout } => {
            if !status.success() {
                return WindowProbeOutcome::NotMapped;
            }
            parse_macos_window_probe_stdout(&stdout, pids)
        }
        TimedCommandOutcome::NotFound => WindowProbeOutcome::Unavailable,
        TimedCommandOutcome::TimedOut => WindowProbeOutcome::TimedOut,
        TimedCommandOutcome::Aborted => WindowProbeOutcome::Aborted,
        TimedCommandOutcome::SpawnFailed => WindowProbeOutcome::NotMapped,
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_window_probe_stdout(stdout: &[u8], pids: &[u32]) -> WindowProbeOutcome {
    let text = String::from_utf8_lossy(stdout);
    for token in text.split([',', '\n', '\r', ' ']) {
        if let Ok(win_pid) = token.trim().parse::<u32>()
            && pids.contains(&win_pid)
        {
            return WindowProbeOutcome::Mapped("macos-window-mapped");
        }
    }
    WindowProbeOutcome::NotMapped
}

#[cfg(target_os = "windows")]
fn check_windows_hwnd_mapped(
    pids: &[u32],
    deadline: Instant,
    should_abort: &mut dyn FnMut() -> bool,
) -> WindowProbeOutcome {
    if pids.is_empty() {
        return WindowProbeOutcome::NotMapped;
    }
    let pid_list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "@(Get-Process -Id {pid_list} -ErrorAction SilentlyContinue | Where-Object {{ $_.MainWindowHandle -ne [IntPtr]::Zero }}).Count"
    );
    let args = ["-NoProfile", "-NonInteractive", "-Command", &script];
    let mut ps_cmd = Command::new("powershell");
    ps_cmd.args(args);
    let (status, stdout) = match run_command_with_deadline(&mut ps_cmd, deadline, should_abort) {
        TimedCommandOutcome::Completed { status, stdout } => (status, stdout),
        TimedCommandOutcome::NotFound => {
            let mut pwsh_cmd = Command::new("pwsh");
            pwsh_cmd.args(args);
            match run_command_with_deadline(&mut pwsh_cmd, deadline, should_abort) {
                TimedCommandOutcome::Completed { status, stdout } => (status, stdout),
                TimedCommandOutcome::NotFound => return WindowProbeOutcome::Unavailable,
                TimedCommandOutcome::TimedOut => return WindowProbeOutcome::TimedOut,
                TimedCommandOutcome::Aborted => return WindowProbeOutcome::Aborted,
                TimedCommandOutcome::SpawnFailed => return WindowProbeOutcome::NotMapped,
            }
        }
        TimedCommandOutcome::TimedOut => return WindowProbeOutcome::TimedOut,
        TimedCommandOutcome::Aborted => return WindowProbeOutcome::Aborted,
        TimedCommandOutcome::SpawnFailed => return WindowProbeOutcome::NotMapped,
    };
    if !status.success() {
        return WindowProbeOutcome::NotMapped;
    }
    let count = String::from_utf8_lossy(&stdout)
        .trim()
        .parse::<usize>()
        .unwrap_or(0);
    if count > 0 {
        WindowProbeOutcome::Mapped("windows-hwnd-mapped")
    } else {
        WindowProbeOutcome::NotMapped
    }
}

fn resolve_app_binary(spec: &AppTargetSpec) -> Option<ResolvedAppInfo> {
    let candidates = candidate_paths_for(spec);
    let found = candidates.into_iter().find(|p| p.is_file())?;
    let canonical = fs::canonicalize(&found).unwrap_or(found);
    let binary_size_bytes = fs::metadata(&canonical).map_or(0, |m| m.len());
    let version = detect_binary_version(&canonical, &spec.name);

    Some(ResolvedAppInfo {
        name: spec.name.clone(),
        binary_path: canonical,
        binary_size_bytes,
        version,
        extra_args: spec.extra_args.clone(),
    })
}

fn candidate_paths_for(spec: &AppTargetSpec) -> Vec<PathBuf> {
    let target_dir = std::env::var("CARGO_TARGET_DIR").ok();
    let local_app_data = std::env::var("LOCALAPPDATA").ok();
    let program_files = std::env::var("ProgramFiles").ok();
    let mut paths = candidate_paths_for_platform(
        spec,
        target_dir.as_deref(),
        local_app_data.as_deref(),
        program_files.as_deref(),
        std::env::consts::EXE_SUFFIX,
    );

    if spec.binary_override.is_none()
        && let Some(in_path) = search_in_path(&spec.name)
    {
        paths.push(in_path);
    }

    paths
}

/// Builds deterministic binary discovery candidates for a given platform executable suffix and
/// environment roots (pure helper so Windows `.exe` discovery can be unit-tested on any host).
#[must_use]
pub fn candidate_paths_for_platform(
    spec: &AppTargetSpec,
    cargo_target_dir: Option<&str>,
    local_app_data: Option<&str>,
    program_files: Option<&str>,
    exe_suffix: &str,
) -> Vec<PathBuf> {
    if let Some(ref explicit) = spec.binary_override {
        return vec![explicit.clone()];
    }

    let mut paths = Vec::new();
    let lower = spec.name.to_ascii_lowercase();

    match lower.as_str() {
        "shale" => {
            let shale_bin = format!("shale{exe_suffix}");
            let shale_app_bin = format!("shale-app{exe_suffix}");
            if let Some(target_dir) = cargo_target_dir {
                let base = PathBuf::from(target_dir);
                paths.push(base.join("release").join(&shale_bin));
                paths.push(base.join("release").join(&shale_app_bin));
            }
            paths.push(PathBuf::from("target").join("release").join(&shale_bin));
            paths.push(PathBuf::from("target").join("release").join(&shale_app_bin));
            if let Some(local) = local_app_data {
                let base = PathBuf::from(local);
                paths.push(base.join("Programs").join("Shale").join(&shale_bin));
                paths.push(base.join("Shale").join(&shale_bin));
            }
            if let Some(pf) = program_files {
                paths.push(PathBuf::from(pf).join("Shale").join(&shale_bin));
            }
            paths.push(PathBuf::from(
                "/Applications/Shale.app/Contents/MacOS/shale",
            ));
            paths.push(PathBuf::from("/usr/local/bin/shale"));
            paths.push(PathBuf::from("/usr/bin/shale"));
        }
        "cherry-studio" | "cherrystudio" => {
            if let Some(local) = local_app_data {
                let base = PathBuf::from(local);
                paths.push(
                    base.join("Programs")
                        .join("Cherry Studio")
                        .join(format!("Cherry Studio{exe_suffix}")),
                );
                paths.push(
                    base.join("Programs")
                        .join("cherry-studio")
                        .join(format!("Cherry Studio{exe_suffix}")),
                );
            }
            paths.push(PathBuf::from(
                "/Applications/Cherry Studio.app/Contents/MacOS/Cherry Studio",
            ));
            paths.push(PathBuf::from("/opt/Cherry Studio/cherry-studio"));
            paths.push(PathBuf::from("/usr/bin/cherry-studio"));
            paths.push(PathBuf::from("/usr/local/bin/cherry-studio"));
        }
        "chatbox" => {
            if let Some(local) = local_app_data {
                let base = PathBuf::from(local);
                paths.push(
                    base.join("Programs")
                        .join("Chatbox")
                        .join(format!("Chatbox{exe_suffix}")),
                );
                paths.push(
                    base.join("Programs")
                        .join("xyz.chatboxapp.app")
                        .join(format!("Chatbox{exe_suffix}")),
                );
            }
            paths.push(PathBuf::from(
                "/Applications/Chatbox.app/Contents/MacOS/Chatbox",
            ));
            paths.push(PathBuf::from("/opt/Chatbox/chatbox"));
            paths.push(PathBuf::from("/usr/bin/chatbox"));
            paths.push(PathBuf::from("/usr/local/bin/chatbox"));
        }
        _ => {
            paths.push(PathBuf::from(&spec.name));
            if !exe_suffix.is_empty() && !spec.name.ends_with(exe_suffix) {
                paths.push(PathBuf::from(format!("{}{exe_suffix}", spec.name)));
            }
        }
    }

    paths
}

fn search_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin_name);
        if full.is_file() {
            return Some(full);
        }
        if !exe_suffix.is_empty() && !bin_name.ends_with(exe_suffix) {
            let with_ext = dir.join(format!("{bin_name}{exe_suffix}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

fn detect_binary_version(binary_path: &Path, app_name: &str) -> String {
    // Only run `--version` auto-probe on known Shale CLI binaries; arbitrary GUI binaries
    // (like Electron apps without `--version` exit handling) might open a full window.
    if app_name.eq_ignore_ascii_case("shale")
        && let Ok(out) = Command::new(binary_path)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !text.is_empty() {
            return text;
        }
    }
    if app_name.eq_ignore_ascii_case("shale") {
        format!("shale {}", env!("CARGO_PKG_VERSION"))
    } else {
        "local-binary".to_owned()
    }
}

/// Formats raw per-run comparison rows using the exact 13-column [`COMPARE_CSV_HEADER`] schema.
#[must_use]
pub fn format_compare_csv(report: &CompareReport) -> String {
    let mut csv = String::with_capacity(256 + report.rows.len() * 180);
    csv.push_str(COMPARE_CSV_HEADER);
    csv.push('\n');

    for r in &report.rows {
        let startup_str = r
            .startup_ms
            .map_or_else(String::new, |ms| format!("{ms:.3}"));
        let pss_str = r.tree_pss_kb.map_or_else(String::new, |v| v.to_string());
        let cols = [
            csv_escape(&r.timestamp_utc),
            csv_escape(&r.os),
            csv_escape(&r.arch),
            csv_escape(&r.cpu),
            csv_escape(&r.gpu),
            csv_escape(&r.app),
            csv_escape(&r.version),
            r.run_index.to_string(),
            startup_str,
            r.tree_rss_kb.to_string(),
            pss_str,
            r.process_count.to_string(),
            csv_escape(&r.notes),
        ];
        csv.push_str(&cols.join(","));
        csv.push('\n');
    }

    csv
}

/// Formats a mandatory hardware disclosure header, seeded dataset & cache-drop disclosure,
/// side-by-side cold/warm median/p95 comparison summary, and Electron import guide in Markdown.
#[must_use]
pub fn format_compare_markdown(report: &CompareReport) -> String {
    let hw = &report.hardware;
    let mut md = String::with_capacity(3072);

    md.push_str("# Cross-Application Desktop Benchmark Comparison\n\n");
    md.push_str("## Hardware & Methodology Disclosure\n\n");
    let _ = writeln!(md, "- **Timestamp (UTC)**: `{}`", hw.timestamp_utc);
    let _ = writeln!(md, "- **OS / Kernel**: {} (`{}`)", hw.os, hw.kernel);
    let _ = writeln!(md, "- **Architecture**: `{}`", hw.arch);
    let _ = writeln!(md, "- **CPU**: {}", hw.cpu_summary());
    let _ = writeln!(md, "- **System RAM**: {} MiB", hw.total_ram_mb);
    let _ = writeln!(md, "- **Graphics / Display**: {}", hw.gpu_and_display);
    let _ = writeln!(md, "- **Run Mode**: `{}`", report.mode.as_str());
    let _ = writeln!(md, "- **Seeded Dataset**: `{}`", report.dataset_label);
    let _ = writeln!(
        md,
        "- **OS Page-Cache Drop (`{}`)**: {}\n",
        report.cache_drop_policy.as_str(),
        report.cache_drop_note
    );

    if !report.summaries.is_empty() {
        md.push_str("### Measured Binaries\n\n");
        for s in &report.summaries {
            let _ = writeln!(
                md,
                "- **`{}`** (`{}`): `{}` ({:.2} MB) — dataset: {}",
                s.info.name,
                s.info.version,
                s.info.binary_path.display(),
                (s.info.binary_size_bytes as f64) / 1_000_000.0,
                s.dataset_status.summary_label()
            );
        }
        md.push('\n');

        if report.mode == CompareRunMode::Both {
            md.push_str("## Side-by-Side Cold vs Warm Summary (`p50` Median / `p95`)\n\n");
            md.push_str("| Application | Dataset | Runs (Cold/Warm) | Cold Startup p50 / p95 (ms) | Warm Startup p50 / p95 (ms) | Cold RSS p50 (MiB) | Warm RSS p50 (MiB) | Tree PSS p50 (MiB) | Processes (p50) |\n");
            md.push_str("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");

            for s in &report.summaries {
                let cold_runs = s.cold.as_ref().map_or(0, |c| c.runs);
                let warm_runs = s.warm.as_ref().map_or(0, |w| w.runs);
                let cold_startup = format_phase_startup_pair(s.cold.as_ref());
                let warm_startup = format_phase_startup_pair(s.warm.as_ref());
                let cold_rss = s.cold.as_ref().map_or_else(
                    || "n/a".to_owned(),
                    |c| format!("{:.2}", c.tree_rss_kb.p50 / 1_024.0),
                );
                let warm_rss = s.warm.as_ref().map_or_else(
                    || "n/a".to_owned(),
                    |w| format!("{:.2}", w.tree_rss_kb.p50 / 1_024.0),
                );
                let pss_col = s
                    .tree_pss_kb
                    .map_or_else(|| "n/a".to_owned(), |p| format!("{:.2}", p.p50 / 1_024.0));
                let _ = writeln!(
                    md,
                    "| **{}** | {} | {}/{} | {} | {} | {} | {} | {} | {:.0} |",
                    s.info.name,
                    s.dataset_status.summary_label(),
                    cold_runs,
                    warm_runs,
                    cold_startup,
                    warm_startup,
                    cold_rss,
                    warm_rss,
                    pss_col,
                    s.process_count.p50
                );
            }
        } else {
            let phase_label = report.mode.as_str();
            let _ = writeln!(
                md,
                "## Summary — `{phase_label}` (`p50` Median / `p95` / `Min`–`Max`)\n"
            );
            md.push_str("| Application | Dataset | Runs | Startup p50 (ms) | Startup p95 (ms) | Tree RSS p50 (MiB) | Tree RSS p95 (MiB) | Tree PSS p50 (MiB) | Processes (p50) |\n");
            md.push_str("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");

            for s in &report.summaries {
                let (startup_p50_col, startup_p95_col) = match s.startup_ms {
                    Some(st) => (format!("{:.2}", st.p50), format!("{:.2}", st.p95)),
                    None => ("unverified".to_owned(), "unverified".to_owned()),
                };
                let rss_p50_mib = s.tree_rss_kb.p50 / 1_024.0;
                let rss_p95_mib = s.tree_rss_kb.p95 / 1_024.0;
                let pss_col = s
                    .tree_pss_kb
                    .map_or_else(|| "n/a".to_owned(), |p| format!("{:.2}", p.p50 / 1_024.0));
                let _ = writeln!(
                    md,
                    "| **{}** | {} | {} | {} | {} | {:.2} | {:.2} | {} | {:.0} |",
                    s.info.name,
                    s.dataset_status.summary_label(),
                    s.runs,
                    startup_p50_col,
                    startup_p95_col,
                    rss_p50_mib,
                    rss_p95_mib,
                    pss_col,
                    s.process_count.p50
                );
            }
        }
    }

    if report.dataset_messages.is_some() || report.dataset_label != "none (empty profile)" {
        let (preset_flag, chatgpt_export_file) = infer_seed_preset_and_export_file(report);
        md.push_str("\n### Seeded Dataset & Electron App Import Protocol\n\n");
        md.push_str("- **Shale**: Receives a fresh copy of the seeded SQLite WAL+FTS5 database automatically via `--db <profile>/data/shale.db`.\n");
        md.push_str("- **Cherry Studio / Chatbox (Electron)**: To benchmark on the identical imported dataset rather than staged JSON exports, run a one-time export & GUI import into reusable profile directories:\n");
        let _ = writeln!(
            md,
            "  1. `shale-bench seed --preset {preset_flag} --out-dir ./bench-seed`"
        );
        let _ = writeln!(
            md,
            "  2. Launch Cherry Studio with `--user-data-dir=./profiles/cherry-studio` and import `./bench-seed/{chatgpt_export_file}`, then quit cleanly."
        );
        let _ = writeln!(
            md,
            "  3. Launch Chatbox with `--user-data-dir=./profiles/chatbox` and import `./bench-seed/{chatgpt_export_file}`, then quit cleanly."
        );
        md.push_str("  4. Re-run `shale-bench compare --dataset ./bench-seed --profile cherry-studio=./profiles/cherry-studio --profile chatbox=./profiles/chatbox --mode both --runs 20`.\n");
    }

    if !report.skipped_apps.is_empty() {
        md.push_str("\n### Unmeasured / Missing Targets on This Host\n\n");
        for (name, reason) in &report.skipped_apps {
            let _ = writeln!(md, "- **`{name}`**: {reason}");
        }
    }

    md
}

fn infer_seed_preset_and_export_file(report: &CompareReport) -> (&'static str, &'static str) {
    let label = report.dataset_label.as_str();
    if label.starts_with("seed_1k ")
        || label == "seed_1k"
        || report.dataset_messages == Some(SeedPreset::OneK.total_messages())
    {
        ("1k", "chatgpt_seed_1k.json")
    } else if label.starts_with("seed_100k ")
        || label == "seed_100k"
        || report.dataset_messages == Some(SeedPreset::HundredK.total_messages())
    {
        ("100k", "chatgpt_seed_100k.json")
    } else {
        ("10k", "chatgpt_seed_10k.json")
    }
}

fn format_phase_startup_pair(phase: Option<&PhaseComparisonStats>) -> String {
    match phase.and_then(|p| p.startup_ms) {
        Some(st) => format!("{:.2} / {:.2}", st.p50, st.p95),
        None => "unverified".to_owned(),
    }
}

/// Applies `--bin name=path` and `--arg name=flag` CLI overrides onto parsed [`AppTargetSpec`] entries.
pub fn apply_target_overrides(
    specs: &mut Vec<AppTargetSpec>,
    bin_overrides: &HashMap<String, PathBuf>,
    arg_overrides: &HashMap<String, Vec<String>>,
) {
    for (name, path) in bin_overrides {
        if let Some(existing) = specs.iter_mut().find(|s| s.name.eq_ignore_ascii_case(name)) {
            existing.binary_override = Some(path.clone());
        } else {
            specs.push(AppTargetSpec {
                name: name.clone(),
                binary_override: Some(path.clone()),
                extra_args: Vec::new(),
            });
        }
    }

    for (name, args) in arg_overrides {
        if let Some(existing) = specs.iter_mut().find(|s| s.name.eq_ignore_ascii_case(name)) {
            existing.extra_args.extend(args.iter().cloned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_paths_include_windows_exe_and_localappdata() {
        let shale = AppTargetSpec::parse_token("shale");
        let paths = candidate_paths_for_platform(
            &shale,
            Some("C:\\src\\target"),
            Some("C:\\Users\\dev\\AppData\\Local"),
            Some("C:\\Program Files"),
            ".exe",
        );
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with(Path::new("release").join("shale.exe")))
        );
        assert!(
            paths
                .iter()
                .any(|p| { p.ends_with(Path::new("Programs").join("Shale").join("shale.exe")) })
        );

        let cherry = AppTargetSpec::parse_token("cherry-studio");
        let cherry_paths = candidate_paths_for_platform(
            &cherry,
            None,
            Some("C:\\Users\\dev\\AppData\\Local"),
            None,
            ".exe",
        );
        assert!(cherry_paths.iter().any(|p| {
            p.ends_with(
                Path::new("Programs")
                    .join("Cherry Studio")
                    .join("Cherry Studio.exe"),
            )
        }));
    }

    #[test]
    fn isolated_launch_spec_sets_cross_platform_envs_and_app_profile_flags() {
        let root = Path::new("isolated_profile_root");
        let shale_info = ResolvedAppInfo {
            name: "shale".to_owned(),
            binary_path: PathBuf::from("shale"),
            binary_size_bytes: 1_024,
            version: "shale 0.1.0".to_owned(),
            extra_args: Vec::new(),
        };
        let shale_spec = build_isolated_launch_spec(&shale_info, root, 1);
        assert!(shale_spec.args.iter().any(|a| a == "--db"));
        assert_eq!(shale_spec.shale_db_path, root.join("data").join("shale.db"));
        assert!(
            shale_spec
                .envs
                .iter()
                .any(|(k, v)| k == "LOCALAPPDATA" && v == &root.join("data"))
        );
        assert!(
            shale_spec
                .envs
                .iter()
                .any(|(k, v)| k == "HOME" && v == &root.join("home"))
        );
        assert!(
            shale_spec
                .envs
                .iter()
                .any(|(k, v)| k == "APPDATA" && v == &root.join("config"))
        );

        let cherry_info = ResolvedAppInfo {
            name: "cherry-studio".to_owned(),
            binary_path: PathBuf::from("cherry-studio"),
            binary_size_bytes: 1_024,
            version: "local-binary".to_owned(),
            extra_args: Vec::new(),
        };
        let cherry_spec = build_isolated_launch_spec(&cherry_info, root, 2);
        assert!(
            cherry_spec
                .args
                .iter()
                .any(|a| a.starts_with("--user-data-dir="))
        );
    }

    #[test]
    fn ready_file_expected_recognizes_shale_and_explicit_flag() {
        assert!(ready_file_expected("shale", &[]));
        assert!(ready_file_expected("Shale", &[]));
        assert!(ready_file_expected(
            "custom-app",
            &["--use-SHALE_BENCH_READY_FILE".to_owned()]
        ));
        assert!(!ready_file_expected("cherry-studio", &[]));
        assert!(!ready_file_expected("chatbox", &[]));
    }

    #[test]
    fn dataset_mode_and_cache_drop_parsers_handle_all_valid_and_invalid_inputs() {
        assert_eq!(CompareDataset::parse("none").unwrap(), CompareDataset::None);
        assert_eq!(
            CompareDataset::parse("1k").unwrap(),
            CompareDataset::Preset(SeedPreset::OneK)
        );
        assert_eq!(
            CompareDataset::parse("10k").unwrap(),
            CompareDataset::Preset(SeedPreset::TenK)
        );
        assert_eq!(
            CompareDataset::parse("100k").unwrap(),
            CompareDataset::Preset(SeedPreset::HundredK)
        );
        assert_eq!(
            CompareDataset::parse("custom:120:20").unwrap(),
            CompareDataset::Custom {
                total_messages: 120,
                messages_per_conversation: 20,
            }
        );
        assert_eq!(
            CompareDataset::parse("/tmp/seed_10k.sqlite").unwrap(),
            CompareDataset::ExistingPath(PathBuf::from("/tmp/seed_10k.sqlite"))
        );
        assert!(CompareDataset::parse("").is_err());
        assert!(CompareDataset::parse("custom:0").is_err());

        assert_eq!(CompareRunMode::parse("both").unwrap(), CompareRunMode::Both);
        assert_eq!(CompareRunMode::parse("cold").unwrap(), CompareRunMode::Cold);
        assert_eq!(CompareRunMode::parse("warm").unwrap(), CompareRunMode::Warm);
        assert!(CompareRunMode::parse("invalid").is_err());

        assert_eq!(
            CacheDropPolicy::parse("auto").unwrap(),
            CacheDropPolicy::Auto
        );
        assert_eq!(
            CacheDropPolicy::parse("never").unwrap(),
            CacheDropPolicy::Never
        );
        assert_eq!(
            CacheDropPolicy::parse("require").unwrap(),
            CacheDropPolicy::Require
        );
        assert!(CacheDropPolicy::parse("bogus").is_err());
    }

    #[test]
    fn stage_profile_dataset_populates_shale_db_and_clones_electron_profiles() {
        let prepared = prepare_dataset(
            &CompareDataset::Custom {
                total_messages: 40,
                messages_per_conversation: 10,
            },
            DEFAULT_SEED,
        )
        .expect("prepare custom seeded dataset");
        assert_eq!(prepared.conversations, Some(4));
        assert_eq!(prepared.messages, Some(40));

        // 1. Shale receives a seeded SQLite database at data/shale.db matching --db.
        let shale_root = TempDir::new().expect("shale root");
        let shale_info = ResolvedAppInfo {
            name: "shale".to_owned(),
            binary_path: PathBuf::from("shale"),
            binary_size_bytes: 1_024,
            version: "shale 0.1.0".to_owned(),
            extra_args: Vec::new(),
        };
        let shale_launch = build_isolated_launch_spec(&shale_info, shale_root.path(), 1);
        let shale_staged =
            stage_profile_dataset(&shale_info, &shale_launch, &prepared, &HashMap::new())
                .expect("stage shale profile");
        assert_eq!(shale_staged.status, ProfileDatasetStatus::SeededSqlite);
        assert!(shale_launch.shale_db_path.is_file());
        let (convs, msgs) = inspect_sqlite_counts(&shale_launch.shale_db_path);
        assert_eq!(convs, Some(4));
        assert_eq!(msgs, Some(40));

        // 2. Electron app without --profile gets staged ChatGPT export and honest status.
        let cherry_root = TempDir::new().expect("cherry root");
        let cherry_info = ResolvedAppInfo {
            name: "cherry-studio".to_owned(),
            binary_path: PathBuf::from("cherry-studio"),
            binary_size_bytes: 2_048,
            version: "local-binary".to_owned(),
            extra_args: Vec::new(),
        };
        let cherry_launch = build_isolated_launch_spec(&cherry_info, cherry_root.path(), 1);
        let cherry_staged =
            stage_profile_dataset(&cherry_info, &cherry_launch, &prepared, &HashMap::new())
                .expect("stage cherry profile");
        assert_eq!(
            cherry_staged.status,
            ProfileDatasetStatus::ExportStagedUnimported
        );
        assert!(
            cherry_staged
                .chatgpt_json_path
                .as_ref()
                .is_some_and(|p| p.is_file())
        );

        // 3. Electron app with --profile clones the pre-imported user-data-dir.
        let preimported = TempDir::new().expect("preimported dir");
        fs::create_dir_all(preimported.path().join("IndexedDB")).expect("mkdir");
        fs::write(
            preimported.path().join("IndexedDB").join("corpus.dat"),
            b"imported-10k",
        )
        .expect("write marker");
        let mut profiles = HashMap::new();
        profiles.insert("cherry-studio".to_owned(), preimported.path().to_path_buf());
        let cherry_root_2 = TempDir::new().expect("cherry root 2");
        let cherry_launch_2 = build_isolated_launch_spec(&cherry_info, cherry_root_2.path(), 2);
        let cherry_staged_2 =
            stage_profile_dataset(&cherry_info, &cherry_launch_2, &prepared, &profiles)
                .expect("stage cherry preimported profile");
        assert!(matches!(
            cherry_staged_2.status,
            ProfileDatasetStatus::SeededProfileDir(_)
        ));
        let cloned_marker = cherry_launch_2
            .user_data_dir
            .join("IndexedDB")
            .join("corpus.dat");
        assert_eq!(
            fs::read(&cloned_marker).expect("read cloned marker"),
            b"imported-10k"
        );
    }

    #[test]
    fn cache_drop_never_policy_returns_disabled() {
        let outcome = attempt_drop_os_page_cache(CacheDropPolicy::Never).expect("never policy");
        assert_eq!(outcome, CacheDropOutcome::Disabled);
        assert!(!outcome.is_dropped());
    }

    #[test]
    fn ready_file_expected_always_enabled_for_shale_and_opt_in_for_other_apps() {
        assert!(ready_file_expected("shale", &[]));
        assert!(ready_file_expected("Shale", &[]));
        assert!(ready_file_expected("SHALE", &[]));
        assert!(!ready_file_expected("cherry-studio", &[]));
        assert!(!ready_file_expected(
            "chatbox",
            &["--disable-gpu".to_owned()]
        ));
        assert!(ready_file_expected(
            "cherry-studio",
            &["--use-SHALE_BENCH_READY_FILE".to_owned()]
        ));
    }

    #[test]
    fn prepare_dataset_rejects_non_sqlite_and_invalid_schema_files() {
        let dir = TempDir::new().expect("temp dir");

        // 1. JSON export file must be rejected fast without mutating or creating WAL sidecars.
        let json_path = dir.path().join("seed_10k.json");
        fs::write(&json_path, r#"{"conversations": []}"#).expect("write json");
        let err = prepare_dataset(
            &CompareDataset::ExistingPath(json_path.clone()),
            DEFAULT_SEED,
        )
        .err()
        .expect("non-SQLite JSON file must fail validation");
        assert!(
            err.to_string().contains("not a valid SQLite 3 database"),
            "unexpected error: {err}"
        );
        assert!(!append_path_suffix(&json_path, "-wal").exists());

        // 2. Empty file must also be rejected without creating a SQLite database.
        let empty_path = dir.path().join("empty.sqlite");
        fs::write(&empty_path, b"").expect("write empty");
        let err = prepare_dataset(&CompareDataset::ExistingPath(empty_path), DEFAULT_SEED)
            .err()
            .expect("empty file must fail validation");
        assert!(
            err.to_string().contains("not a valid SQLite 3 database"),
            "unexpected error: {err}"
        );

        // 3. Valid SQLite 3 DB missing Shale's conversations/messages tables must be rejected.
        let wrong_schema_path = dir.path().join("other.sqlite");
        {
            let conn = rusqlite::Connection::open(&wrong_schema_path).expect("open other sqlite");
            conn.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY);", [])
                .expect("create unrelated table");
        }
        let err = prepare_dataset(
            &CompareDataset::ExistingPath(wrong_schema_path),
            DEFAULT_SEED,
        )
        .err()
        .expect("SQLite file without conversations/messages tables must fail validation");
        assert!(
            err.to_string()
                .contains("missing required 'conversations' and/or 'messages' tables"),
            "unexpected error: {err}"
        );

        // 4. Genuine seeded SQLite database succeeds and reports exact counts.
        let valid_dir = TempDir::new().expect("valid dir");
        let valid_sqlite = valid_dir.path().join("seed_40.sqlite");
        let cfg = SeedConfig::custom(DEFAULT_SEED, 40, 10);
        seed_sqlite_database(cfg, &valid_sqlite).expect("seed valid sqlite");
        let prepared = prepare_dataset(&CompareDataset::ExistingPath(valid_sqlite), DEFAULT_SEED)
            .expect("valid seeded sqlite must load");
        assert_eq!(prepared.conversations, Some(4));
        assert_eq!(prepared.messages, Some(40));
    }

    #[test]
    fn markdown_import_protocol_matches_selected_dataset_preset() {
        let make_report = |label: &str, messages: Option<usize>| CompareReport {
            hardware: HardwareInfo {
                timestamp_utc: "2026-12-16T00:00:00Z".to_owned(),
                os: "Linux".to_owned(),
                kernel: "6.8".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "Test CPU".to_owned(),
                logical_cores: 8,
                total_ram_mb: 16_384,
                gpu_and_display: "headless".to_owned(),
                rustc_version: "rustc 1.85.0".to_owned(),
                build_profile: "debug".to_owned(),
            },
            mode: CompareRunMode::Both,
            dataset_label: label.to_owned(),
            dataset_conversations: Some(50),
            dataset_messages: messages,
            cache_drop_policy: CacheDropPolicy::Auto,
            cache_drop_note: "disabled".to_owned(),
            summaries: Vec::new(),
            rows: Vec::new(),
            skipped_apps: Vec::new(),
        };

        let md_1k =
            format_compare_markdown(&make_report("seed_1k (50 chats, 1000 msgs)", Some(1_000)));
        assert!(md_1k.contains("shale-bench seed --preset 1k --out-dir ./bench-seed"));
        assert!(md_1k.contains("./bench-seed/chatgpt_seed_1k.json"));

        let md_100k = format_compare_markdown(&make_report(
            "seed_100k (2000 chats, 100000 msgs)",
            Some(100_000),
        ));
        assert!(md_100k.contains("shale-bench seed --preset 100k --out-dir ./bench-seed"));
        assert!(md_100k.contains("./bench-seed/chatgpt_seed_100k.json"));
    }

    /// Ends a test whose helper process never makes progress. No passing test waits for it, and
    /// no assertion depends on how quickly a helper starts (`powershell` can take seconds).
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Blocks until `pid_file` holds the complete PID written by a hanging probe helper, which
    /// proves that the helper is running.
    fn wait_for_helper_pid(pid_file: &Path) -> u32 {
        let started = Instant::now();
        loop {
            // The trailing newline marks the write as complete.
            if let Ok(text) = fs::read_to_string(pid_file)
                && text.ends_with('\n')
            {
                return text.trim().parse().expect("valid probe helper PID");
            }
            assert!(
                started.elapsed() < HANG_GUARD,
                "probe helper never recorded its PID"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Builds a `should_abort` callback that never aborts, but holds the runner's polling loop
    /// until the helper is running and `deadline` has passed. The runner then always sees an
    /// expired deadline with a live helper, however long the helper took to start.
    fn hold_until_helper_runs_past(deadline: Instant, pid_file: &Path) -> impl FnMut() -> bool {
        let mut spawned = false;
        move || {
            // The first call happens before the helper is spawned.
            if std::mem::replace(&mut spawned, true) {
                wait_for_helper_pid(pid_file);
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
            false
        }
    }

    struct TestChildGuard(Child);

    impl Drop for TestChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn test_app_info() -> ResolvedAppInfo {
        ResolvedAppInfo {
            name: "silent-app".to_owned(),
            binary_path: PathBuf::from("silent-app"),
            binary_size_bytes: 0,
            version: "test".to_owned(),
            extra_args: Vec::new(),
        }
    }

    #[cfg(windows)]
    fn escape_ps_single_quoted(value: &str) -> String {
        value.replace('\'', "''")
    }

    fn spawn_silent_target_child() -> TestChildGuard {
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exec sleep 120"]);
            cmd
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 120",
            ]);
            cmd
        };
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn silent target child");
        TestChildGuard(child)
    }

    fn make_hanging_probe_command(pid_file: &Path) -> Command {
        #[cfg(unix)]
        {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                "printf '%s\\n' \"$$\" > \"$1\"; exec sleep 120",
                "_",
                &pid_file.to_string_lossy(),
            ]);
            cmd
        }
        #[cfg(windows)]
        {
            let escaped = escape_ps_single_quoted(&pid_file.to_string_lossy());
            let script =
                format!("Set-Content -Path '{escaped}' -Value $PID; Start-Sleep -Seconds 120");
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            cmd
        }
    }

    fn make_fast_output_probe_command(output: &str, exit_code: i32) -> Command {
        #[cfg(unix)]
        {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                "printf '%s' \"$1\"; exit \"$2\"",
                "_",
                output,
                &exit_code.to_string(),
            ]);
            cmd
        }
        #[cfg(windows)]
        {
            let escaped = escape_ps_single_quoted(output);
            let script = format!("Write-Host -NoNewline '{escaped}'; exit {exit_code}");
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            cmd
        }
    }

    fn make_marker_command(marker_file: &Path) -> Command {
        #[cfg(unix)]
        {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                "printf 'ran' > \"$1\"",
                "_",
                &marker_file.to_string_lossy(),
            ]);
            cmd
        }
        #[cfg(windows)]
        {
            let escaped = escape_ps_single_quoted(&marker_file.to_string_lossy());
            let script = format!("Set-Content -Path '{escaped}' -Value 'ran'");
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            cmd
        }
    }

    fn make_large_stdout_command() -> Command {
        #[cfg(unix)]
        {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "dd if=/dev/zero bs=1024 count=130 2>/dev/null"]);
            cmd
        }
        #[cfg(windows)]
        {
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::Out.Write(('x' * 133120))",
            ]);
            cmd
        }
    }

    fn process_is_alive(pid: u32) -> bool {
        #[cfg(unix)]
        {
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
        #[cfg(windows)]
        {
            let script = format!(
                "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
            );
            Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    }

    #[test]
    fn macos_window_probe_command_targets_osascript_system_events() {
        let cmd = macos_window_probe_command();
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new("osascript"));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], std::ffi::OsStr::new("-e"));
        assert_eq!(args[1], std::ffi::OsStr::new(MACOS_WINDOW_PROBE_SCRIPT));
    }

    #[test]
    fn parse_macos_window_probe_stdout_matches_exact_pids() {
        assert_eq!(
            parse_macos_window_probe_stdout(b"100, 200, 300\n", &[200]),
            WindowProbeOutcome::Mapped("macos-window-mapped")
        );
        assert_eq!(
            parse_macos_window_probe_stdout(b"1200, 2001\n", &[200]),
            WindowProbeOutcome::NotMapped
        );
        assert_eq!(
            parse_macos_window_probe_stdout(b"", &[200]),
            WindowProbeOutcome::NotMapped
        );
        assert_eq!(
            parse_macos_window_probe_stdout(b"not-a-pid", &[200]),
            WindowProbeOutcome::NotMapped
        );
    }

    #[test]
    fn run_command_with_deadline_kills_and_reaps_hung_subprocess() {
        let dir = TempDir::new().expect("tempdir");
        let pid_file = dir.path().join("hung_probe.pid");
        let mut cmd = make_hanging_probe_command(&pid_file);

        let deadline = Instant::now() + Duration::from_millis(250);
        let mut hold = hold_until_helper_runs_past(deadline, &pid_file);
        let outcome = run_command_with_deadline(&mut cmd, deadline, &mut hold);

        assert!(
            matches!(outcome, TimedCommandOutcome::TimedOut),
            "expected TimedOut for hung subprocess, got {outcome:?}"
        );
        let probe_pid = wait_for_helper_pid(&pid_file);
        assert!(
            !process_is_alive(probe_pid),
            "timed-out probe helper PID {probe_pid} must be killed and reaped before returning"
        );
    }

    #[test]
    fn process_tree_lookup_honors_deadline_and_reaps_hung_query() {
        let dir = TempDir::new().expect("tempdir");
        let pid_file = dir.path().join("hung_query.pid");
        let marker_file = dir.path().join("second_query_ran.txt");
        let queries = vec![
            make_hanging_probe_command(&pid_file),
            make_marker_command(&marker_file),
        ];

        let deadline = Instant::now() + Duration::from_millis(250);
        let mut hold = hold_until_helper_runs_past(deadline, &pid_file);
        let result = query_process_tree_pids(10, queries, deadline, &mut hold);

        assert_eq!(result, Err(WindowProbeOutcome::TimedOut));
        assert!(!process_is_alive(wait_for_helper_pid(&pid_file)));
        assert!(
            !marker_file.exists(),
            "an expired deadline must not start the fallback query"
        );
    }

    #[test]
    fn process_tree_lookup_aborts_hung_query() {
        let dir = TempDir::new().expect("tempdir");
        let pid_file = dir.path().join("aborted_query.pid");
        let mut spawned = false;
        let mut abort_once_running = || {
            let running = std::mem::replace(&mut spawned, true);
            if running {
                wait_for_helper_pid(&pid_file);
            }
            running
        };

        let result = query_process_tree_pids(
            10,
            vec![make_hanging_probe_command(&pid_file)],
            Instant::now() + HANG_GUARD * 2,
            &mut abort_once_running,
        );

        assert_eq!(result, Err(WindowProbeOutcome::Aborted));
        assert!(!process_is_alive(wait_for_helper_pid(&pid_file)));
    }

    #[test]
    fn process_tree_lookup_falls_back_when_queries_are_unusable() {
        let dir = TempDir::new().expect("tempdir");
        let missing = || Command::new(dir.path().join("nonexistent-query"));
        let deadline = Instant::now() + HANG_GUARD;

        let table = make_fast_output_probe_command("10 1 5\n11 10 5\n20 1 5", 0);
        assert_eq!(
            query_process_tree_pids(10, vec![missing(), table], deadline, &mut || false),
            Ok(vec![10, 11])
        );
        assert_eq!(
            query_process_tree_pids(10, vec![missing()], deadline, &mut || false),
            Ok(vec![10])
        );
    }

    #[test]
    fn run_command_with_deadline_skips_spawn_when_deadline_already_expired() {
        let dir = TempDir::new().expect("tempdir");
        let marker_file = dir.path().join("should_not_exist.txt");
        let mut cmd = make_marker_command(&marker_file);

        let outcome = run_command_with_deadline(&mut cmd, Instant::now(), &mut || false);
        assert!(matches!(outcome, TimedCommandOutcome::TimedOut));
        assert!(
            !marker_file.exists(),
            "expired deadline must not spawn probe helper"
        );
    }

    #[test]
    fn run_command_with_deadline_handles_large_stdout_without_pipe_deadlock() {
        let mut cmd = make_large_stdout_command();
        let deadline = Instant::now() + HANG_GUARD;
        match run_command_with_deadline(&mut cmd, deadline, &mut || false) {
            TimedCommandOutcome::Completed { status, stdout } => {
                assert!(status.success(), "expected exit 0, got {status}");
                assert!(
                    stdout.len() >= 131_072,
                    "expected >= 128 KiB stdout without pipe deadlock, got {} bytes",
                    stdout.len()
                );
            }
            other => panic!("expected Completed for large stdout command, got {other:?}"),
        }
    }

    #[test]
    fn macos_window_probe_enforces_startup_deadline_and_reaps_stuck_helper() {
        let dir = TempDir::new().expect("tempdir");
        let ready_file = dir.path().join("ready.txt");
        let pid_file = dir.path().join("stuck_osascript.pid");
        let app = test_app_info();
        let mut target = spawn_silent_target_child();

        let t0 = Instant::now();
        let mut probe_calls = 0usize;
        let result = wait_for_startup_readiness(
            &app,
            LaunchPhase::Cold,
            1,
            &mut target.0,
            &ready_file,
            t0,
            Duration::from_millis(120),
            true,
            Duration::from_millis(15),
            |root_pid, deadline, should_abort| {
                probe_calls += 1;
                let mut cmd = make_hanging_probe_command(&pid_file);
                check_macos_window_mapped_with_command(
                    &mut cmd,
                    &[root_pid],
                    deadline,
                    should_abort,
                )
            },
        )
        .expect("startup wait should complete cleanly on probe timeout");
        let elapsed = t0.elapsed();

        assert_eq!(
            result.startup_ms, None,
            "must not fabricate startup_ms when probe times out at startup deadline"
        );
        assert_eq!(result.readiness_signal, "unverified-timeout");
        assert_eq!(
            probe_calls, 1,
            "should invoke probe once and exit immediately once startup deadline expires"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "120 ms startup deadline with stuck probe took {elapsed:?}"
        );
        if let Ok(pid_text) = fs::read_to_string(&pid_file)
            && let Ok(probe_pid) = pid_text.trim().parse::<u32>()
        {
            assert!(
                !process_is_alive(probe_pid),
                "stuck probe helper PID {probe_pid} must be killed and reaped at startup deadline"
            );
        }
    }

    #[test]
    fn macos_window_probe_succeeds_when_target_pid_is_mapped() {
        let dir = TempDir::new().expect("tempdir");
        let ready_file = dir.path().join("ready.txt");
        let app = test_app_info();
        let mut target = spawn_silent_target_child();

        let t0 = Instant::now();
        let mut probe_calls = 0usize;
        let result = wait_for_startup_readiness(
            &app,
            LaunchPhase::Cold,
            1,
            &mut target.0,
            &ready_file,
            t0,
            HANG_GUARD,
            true,
            Duration::from_millis(10),
            |root_pid, deadline, should_abort| {
                probe_calls += 1;
                let mut cmd = if probe_calls == 1 {
                    make_fast_output_probe_command("42, 999999", 0)
                } else {
                    make_fast_output_probe_command(&format!("42, {root_pid}, 999999"), 0)
                };
                check_macos_window_mapped_with_command(
                    &mut cmd,
                    &[root_pid],
                    deadline,
                    should_abort,
                )
            },
        )
        .expect("startup wait should detect mapped window");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

        assert_eq!(probe_calls, 2);
        assert_eq!(result.readiness_signal, "macos-window-mapped");
        assert!(
            result
                .startup_ms
                .is_some_and(|ms| ms > 0.0 && ms <= elapsed_ms),
            "startup_ms must be measured within the {elapsed_ms} ms wait: {:?}",
            result.startup_ms
        );
    }

    #[test]
    fn macos_window_probe_disables_probing_when_helper_is_unavailable() {
        let dir = TempDir::new().expect("tempdir");
        let ready_file = dir.path().join("ready.txt");
        let missing_bin = dir.path().join("nonexistent-osascript-helper");
        let app = test_app_info();
        let mut target = spawn_silent_target_child();

        let t0 = Instant::now();
        let mut probe_calls = 0usize;
        let result = wait_for_startup_readiness(
            &app,
            LaunchPhase::Cold,
            1,
            &mut target.0,
            &ready_file,
            t0,
            Duration::from_millis(100),
            true,
            Duration::from_millis(15),
            |root_pid, deadline, should_abort| {
                probe_calls += 1;
                let mut cmd = Command::new(&missing_bin);
                check_macos_window_mapped_with_command(
                    &mut cmd,
                    &[root_pid],
                    deadline,
                    should_abort,
                )
            },
        )
        .expect("startup wait should tolerate unavailable probe helper");
        let elapsed = t0.elapsed();

        assert_eq!(
            probe_calls, 1,
            "unavailable probe must disable further window probing for the run"
        );
        assert_eq!(result.startup_ms, None);
        assert_eq!(result.readiness_signal, "unverified-timeout");
        assert!(
            elapsed < Duration::from_secs(3),
            "unavailable probe startup wait took {elapsed:?}"
        );
    }

    #[test]
    fn macos_window_probe_aborts_stuck_helper_when_ready_file_appears() {
        let dir = TempDir::new().expect("tempdir");
        let ready_file = dir.path().join("ready.txt");
        let pid_file = dir.path().join("aborted_probe.pid");
        let app = test_app_info();
        let mut target = spawn_silent_target_child();

        // Signal readiness only once the stuck helper is known to be running.
        let ready_writer_path = ready_file.clone();
        let writer_pid_file = pid_file.clone();
        let writer = thread::spawn(move || {
            let probe_pid = wait_for_helper_pid(&writer_pid_file);
            let ready_at = Instant::now();
            fs::write(&ready_writer_path, "ready\n").expect("write ready file");
            (probe_pid, ready_at)
        });

        let t0 = Instant::now();
        let result = wait_for_startup_readiness(
            &app,
            LaunchPhase::Cold,
            1,
            &mut target.0,
            &ready_file,
            t0,
            HANG_GUARD * 2,
            true,
            Duration::from_millis(10),
            |root_pid, deadline, should_abort| {
                let mut cmd = make_hanging_probe_command(&pid_file);
                check_macos_window_mapped_with_command(
                    &mut cmd,
                    &[root_pid],
                    deadline,
                    should_abort,
                )
            },
        )
        .expect("ready file should abort stuck probe cleanly");
        let returned_at = Instant::now();
        let (probe_pid, ready_at) = writer.join().expect("ready file writer");

        assert_eq!(result.readiness_signal, "ready-file-signal");
        let ready_ms = ready_at.saturating_duration_since(t0).as_secs_f64() * 1_000.0;
        assert!(
            result.startup_ms.is_some_and(|ms| ms >= ready_ms),
            "startup_ms {:?} must not precede the ready file at {ready_ms} ms",
            result.startup_ms
        );
        let abort_latency = returned_at.saturating_duration_since(ready_at);
        assert!(
            abort_latency < Duration::from_secs(3),
            "ready file did not abort stuck probe promptly: {abort_latency:?}"
        );
        assert!(
            !process_is_alive(probe_pid),
            "aborted probe helper PID {probe_pid} must be killed and reaped"
        );
    }
}
