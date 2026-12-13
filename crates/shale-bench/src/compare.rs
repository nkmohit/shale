//! Cross-application desktop startup and full child-process tree RSS/PSS comparison harness.
//!
//! Implements `shale-bench compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv`:
//! - Discloses full host hardware, OS/kernel, CPU, RAM, GPU/display, and exact binary metadata
//! - Executes `N` cold launches per app with isolated profile directories (or `--warm-profile`)
//! - Walks the entire child-process tree (`/proc/<pid>/stat` PPID graph on Linux summing both
//!   `VmRSS` and `smaps_rollup` `Pss`; `ps -eo pid=,ppid=,rss=` on macOS) across main, renderer,
//!   GPU, and utility processes
//! - Computes `p50` (median), `p95`, `min`, and `max`, and writes the exact 13-column CSV schema.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::hardware::{HardwareInfo, sample_process_tree_memory, terminate_process_tree};
use crate::stats::{SummaryStats, csv_escape};

/// Exact 13-column CSV header mandated for cross-application desktop comparisons.
pub const COMPARE_CSV_HEADER: &str = "timestamp_utc,os,arch,cpu,gpu,app,version,run_index,startup_ms,tree_rss_kb,tree_pss_kb,process_count,notes";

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
    /// Number of cold launches per application (default: `20`).
    pub runs: usize,
    /// Idle settle wait in milliseconds before walking process-tree RSS/PSS (default: `5,000` ms).
    pub settle_ms: u64,
    /// Maximum startup readiness poll timeout in milliseconds (default: `15,000` ms).
    pub startup_timeout_ms: u64,
    /// Reuse a warm profile directory across runs instead of a fresh isolated directory per run.
    pub warm_profile: bool,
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
            warm_profile: false,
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
    pub run_index: usize,
    pub startup_ms: f64,
    pub tree_rss_kb: u64,
    pub tree_pss_kb: Option<u64>,
    pub process_count: usize,
    pub notes: String,
}

/// Aggregated statistics (`p50`, `p95`, `min`, `max`) across all runs of one application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppComparisonSummary {
    pub info: ResolvedAppInfo,
    pub startup_ms: SummaryStats,
    pub tree_rss_kb: SummaryStats,
    pub tree_pss_kb: Option<SummaryStats>,
    pub process_count: SummaryStats,
}

/// Full output from [`run_comparison`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareReport {
    pub hardware: HardwareInfo,
    pub warm_profile: bool,
    pub summaries: Vec<AppComparisonSummary>,
    pub rows: Vec<CompareRunRow>,
    pub skipped_apps: Vec<(String, String)>,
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

    let mut rows = Vec::with_capacity(resolved_apps.len() * config.runs);
    let mut summaries = Vec::with_capacity(resolved_apps.len());

    for app_info in resolved_apps {
        let shared_warm_dir = if config.warm_profile {
            Some(TempDir::new().context("failed to create warm profile directory")?)
        } else {
            None
        };

        let mut startup_samples = Vec::with_capacity(config.runs);
        let mut rss_samples = Vec::with_capacity(config.runs);
        let mut pss_samples = Vec::with_capacity(config.runs);
        let mut proc_samples = Vec::with_capacity(config.runs);

        for run_idx in 1..=config.runs {
            let cold_dir = if shared_warm_dir.is_none() {
                Some(TempDir::new().context("failed to create isolated cold profile directory")?)
            } else {
                None
            };

            let profile_root = match (&shared_warm_dir, &cold_dir) {
                (Some(w), _) => w.path(),
                (_, Some(c)) => c.path(),
                _ => Path::new("/tmp"),
            };

            let row = execute_single_app_run(
                &hardware,
                &app_info,
                run_idx,
                profile_root,
                config.warm_profile,
                config.settle_ms,
                config.startup_timeout_ms,
            )?;

            startup_samples.push(row.startup_ms);
            rss_samples.push(row.tree_rss_kb as f64);
            if let Some(pss) = row.tree_pss_kb {
                pss_samples.push(pss as f64);
            }
            proc_samples.push(row.process_count as f64);
            rows.push(row);
        }

        let tree_pss_stats =
            (!pss_samples.is_empty()).then(|| SummaryStats::from_samples(&pss_samples));

        summaries.push(AppComparisonSummary {
            info: app_info,
            startup_ms: SummaryStats::from_samples(&startup_samples),
            tree_rss_kb: SummaryStats::from_samples(&rss_samples),
            tree_pss_kb: tree_pss_stats,
            process_count: SummaryStats::from_samples(&proc_samples),
        });
    }

    Ok(CompareReport {
        hardware,
        warm_profile: config.warm_profile,
        summaries,
        rows,
        skipped_apps,
    })
}

fn execute_single_app_run(
    hardware: &HardwareInfo,
    app: &ResolvedAppInfo,
    run_index: usize,
    profile_root: &Path,
    warm_profile: bool,
    settle_ms: u64,
    startup_timeout_ms: u64,
) -> Result<CompareRunRow> {
    let cfg_dir = profile_root.join("config");
    let data_dir = profile_root.join("data");
    let cache_dir = profile_root.join("cache");
    let _ = fs::create_dir_all(&cfg_dir);
    let _ = fs::create_dir_all(&data_dir);
    let _ = fs::create_dir_all(&cache_dir);

    let ready_file = profile_root.join(format!("ready_run_{run_index}.flag"));
    let _ = fs::remove_file(&ready_file);

    let mut cmd = Command::new(&app.binary_path);
    cmd.args(&app.extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("SHALE_BENCH_READY_FILE", &ready_file);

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
    let fallback_live_threshold = Duration::from_millis(settle_ms.clamp(6, 50));
    let mut startup_ms: Option<f64> = None;
    let mut readiness_signal = "process-tree-live";

    while t0.elapsed() < timeout {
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
                "application '{}' exited prematurely during startup on run {} with status {}",
                app.name,
                run_index,
                status
            );
        }

        let snap = sample_process_tree_memory(root_pid);
        if snap.process_count > 0 && snap.tree_rss_kb > 0 {
            if check_x11_window_mapped(&snap.pids) {
                startup_ms = Some(t0.elapsed().as_secs_f64() * 1_000.0);
                readiness_signal = "x11-window-mapped";
                break;
            }
            if t0.elapsed() >= fallback_live_threshold && !ready_file_expected(&app.extra_args) {
                startup_ms = Some(t0.elapsed().as_secs_f64() * 1_000.0);
                readiness_signal = "process-tree-live";
                break;
            }
        }

        thread::sleep(Duration::from_millis(2));
    }

    let recorded_startup_ms = startup_ms.unwrap_or_else(|| t0.elapsed().as_secs_f64() * 1_000.0);

    // Wait for idle settle so child/renderer/GPU helper processes reach steady-state RSS.
    if settle_ms > 0 {
        let settle_deadline = Instant::now() + Duration::from_millis(settle_ms);
        while Instant::now() < settle_deadline {
            if let Some(status) = child.try_wait()? {
                bail!(
                    "application '{}' exited during settle window on run {} with status {}",
                    app.name,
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

    let profile_tag = if warm_profile {
        "warm-profile"
    } else {
        "cold-isolated-profile"
    };
    let notes = format!(
        "{profile_tag}; signal={readiness_signal}; bin={}",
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
        run_index,
        startup_ms: recorded_startup_ms,
        tree_rss_kb: tree_mem.tree_rss_kb,
        tree_pss_kb: tree_mem.tree_pss_kb,
        process_count: tree_mem.process_count,
        notes,
    })
}

fn ready_file_expected(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|a| a.contains("SHALE_BENCH_READY_FILE"))
}

fn check_x11_window_mapped(pids: &[u32]) -> bool {
    // Fast best-effort X11 check only when an X server is active and `xprop` is available.
    if std::env::var_os("DISPLAY").is_none() || pids.is_empty() {
        return false;
    }
    let Ok(out) = Command::new("xprop")
        .args(["-root", "_NET_CLIENT_LIST"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let Some((_, ids_part)) = listing.split_once('#') else {
        return false;
    };
    for win_id in ids_part.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Ok(win_out) = Command::new("xprop")
            .args(["-id", win_id, "_NET_WM_PID"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !win_out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&win_out.stdout);
        if let Some((_, pid_str)) = text.split_once('=')
            && let Ok(win_pid) = pid_str.trim().parse::<u32>()
            && pids.contains(&win_pid)
        {
            return true;
        }
    }
    false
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
    if let Some(ref explicit) = spec.binary_override {
        return vec![explicit.clone()];
    }

    let mut paths = Vec::new();
    let lower = spec.name.to_ascii_lowercase();

    match lower.as_str() {
        "shale" => {
            if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
                let base = PathBuf::from(target_dir);
                paths.push(base.join("release/shale"));
                paths.push(base.join("release/shale-app"));
            }
            paths.push(PathBuf::from("target/release/shale"));
            paths.push(PathBuf::from("target/release/shale-app"));
            paths.push(PathBuf::from(
                "/Applications/Shale.app/Contents/MacOS/shale",
            ));
            paths.push(PathBuf::from("/usr/local/bin/shale"));
            paths.push(PathBuf::from("/usr/bin/shale"));
        }
        "cherry-studio" | "cherrystudio" => {
            paths.push(PathBuf::from(
                "/Applications/Cherry Studio.app/Contents/MacOS/Cherry Studio",
            ));
            paths.push(PathBuf::from("/opt/Cherry Studio/cherry-studio"));
            paths.push(PathBuf::from("/usr/bin/cherry-studio"));
            paths.push(PathBuf::from("/usr/local/bin/cherry-studio"));
        }
        "chatbox" => {
            paths.push(PathBuf::from(
                "/Applications/Chatbox.app/Contents/MacOS/Chatbox",
            ));
            paths.push(PathBuf::from("/opt/Chatbox/chatbox"));
            paths.push(PathBuf::from("/usr/bin/chatbox"));
            paths.push(PathBuf::from("/usr/local/bin/chatbox"));
        }
        _ => {
            paths.push(PathBuf::from(&spec.name));
        }
    }

    if let Some(in_path) = search_in_path(&spec.name) {
        paths.push(in_path);
    }

    paths
}

fn search_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin_name);
        if full.is_file() {
            return Some(full);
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
            format!("{:.3}", r.startup_ms),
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

/// Formats a mandatory hardware disclosure header and median/p95 comparison summary in Markdown.
#[must_use]
pub fn format_compare_markdown(report: &CompareReport) -> String {
    let hw = &report.hardware;
    let mut md = String::with_capacity(2048);

    md.push_str("# Cross-Application Desktop Benchmark Comparison\n\n");
    md.push_str("## Hardware & Binary Disclosure\n\n");
    let _ = writeln!(md, "- **Timestamp (UTC)**: `{}`", hw.timestamp_utc);
    let _ = writeln!(md, "- **OS / Kernel**: {} (`{}`)", hw.os, hw.kernel);
    let _ = writeln!(md, "- **Architecture**: `{}`", hw.arch);
    let _ = writeln!(md, "- **CPU**: {}", hw.cpu_summary());
    let _ = writeln!(md, "- **System RAM**: {} MiB", hw.total_ram_mb);
    let _ = writeln!(md, "- **Graphics / Display**: {}", hw.gpu_and_display);
    let _ = writeln!(
        md,
        "- **Profile Protocol**: `{}`\n",
        if report.warm_profile {
            "warm-profile"
        } else {
            "cold-isolated-profile"
        }
    );

    if !report.summaries.is_empty() {
        md.push_str("### Measured Binaries\n\n");
        for s in &report.summaries {
            let _ = writeln!(
                md,
                "- **`{}`** (`{}`): `{}` ({:.2} MB)",
                s.info.name,
                s.info.version,
                s.info.binary_path.display(),
                (s.info.binary_size_bytes as f64) / 1_000_000.0
            );
        }
        md.push('\n');

        md.push_str("## Summary (`p50` Median / `p95` / `Min`–`Max`)\n\n");
        md.push_str("| Application | Runs | Startup p50 (ms) | Startup p95 (ms) | Tree RSS p50 (MiB) | Tree RSS p95 (MiB) | Tree PSS p50 (MiB) | Processes (p50) |\n");
        md.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");

        for s in &report.summaries {
            let rss_p50_mib = s.tree_rss_kb.p50 / 1_024.0;
            let rss_p95_mib = s.tree_rss_kb.p95 / 1_024.0;
            let pss_col = s
                .tree_pss_kb
                .map_or_else(|| "n/a".to_owned(), |p| format!("{:.2}", p.p50 / 1_024.0));
            let _ = writeln!(
                md,
                "| **{}** | {} | {:.2} | {:.2} | {:.2} | {:.2} | {} | {:.0} |",
                s.info.name,
                s.startup_ms.count,
                s.startup_ms.p50,
                s.startup_ms.p95,
                rss_p50_mib,
                rss_p95_mib,
                pss_col,
                s.process_count.p50
            );
        }
    }

    if !report.skipped_apps.is_empty() {
        md.push_str("\n### Unmeasured / Missing Targets on This Host\n\n");
        for (name, reason) in &report.skipped_apps {
            let _ = writeln!(md, "- **`{name}`**: {reason}");
        }
    }

    md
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
