//! Cross-application desktop startup and full child-process tree RSS/PSS comparison harness.
//!
//! Implements `shale-bench compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv`:
//! - Discloses full host hardware, OS/kernel, CPU, RAM, GPU/display, and exact binary metadata
//! - Executes `N` cold launches per app with cross-platform isolated temporary profile directories
//!   (`HOME`, `XDG_*`, `APPDATA`, `LOCALAPPDATA`, `USERPROFILE`, `--db` for Shale, `--user-data-dir`
//!   for Electron apps) or `--warm-profile`
//! - Measures first-frame readiness honestly via `SHALE_BENCH_READY_FILE` or throttled native window
//!   mapping checks (X11 `_NET_WM_PID`, macOS System Events, Windows `MainWindowHandle`), marking
//!   unverified timeouts explicitly as `None` / `signal=unverified-timeout` rather than fabricating a
//!   fallback timer
//! - Walks the entire child-process tree (Linux `/proc`, macOS `ps`, Windows CIM `Win32_Process`)
//!   across main, renderer, GPU, and utility processes
//! - Computes `p50` (median), `p95`, `min`, and `max`, and writes the exact 13-column CSV schema.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::hardware::{
    HardwareInfo, collect_process_tree_pids, sample_process_tree_memory, terminate_process_tree,
};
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
    /// Verified first-frame startup latency in ms (`None` if no verified readiness signal arrived
    /// before `startup_timeout_ms`, never fabricated from a process-alive fallback).
    pub startup_ms: Option<f64>,
    pub tree_rss_kb: u64,
    pub tree_pss_kb: Option<u64>,
    pub process_count: usize,
    pub notes: String,
}

/// Aggregated statistics (`p50`, `p95`, `min`, `max`) across all runs of one application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppComparisonSummary {
    pub info: ResolvedAppInfo,
    pub runs: usize,
    pub verified_startup_runs: usize,
    pub startup_ms: Option<SummaryStats>,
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
            args.push(data_dir.join("shale.db").to_string_lossy().into_owned());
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
    }
}

fn is_electron_target(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "cherry-studio" | "cherrystudio" | "chatbox" | "electron" | "chatgpt" | "claude"
    )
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

            let fallback_temp = std::env::temp_dir();
            let profile_root = match (&shared_warm_dir, &cold_dir) {
                (Some(w), _) => w.path(),
                (_, Some(c)) => c.path(),
                _ => fallback_temp.as_path(),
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

            if let Some(ms) = row.startup_ms {
                startup_samples.push(ms);
            }
            rss_samples.push(row.tree_rss_kb as f64);
            if let Some(pss) = row.tree_pss_kb {
                pss_samples.push(pss as f64);
            }
            proc_samples.push(row.process_count as f64);
            rows.push(row);
        }

        let startup_stats =
            (!startup_samples.is_empty()).then(|| SummaryStats::from_samples(&startup_samples));
        let tree_pss_stats =
            (!pss_samples.is_empty()).then(|| SummaryStats::from_samples(&pss_samples));

        summaries.push(AppComparisonSummary {
            info: app_info,
            runs: config.runs,
            verified_startup_runs: startup_samples.len(),
            startup_ms: startup_stats,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowProbeOutcome {
    Mapped(&'static str),
    NotMapped,
    Unavailable,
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
    let launch = build_isolated_launch_spec(app, profile_root, run_index);
    let _ = fs::create_dir_all(&launch.home_dir);
    let _ = fs::create_dir_all(launch.home_dir.join("Library").join("Application Support"));
    let _ = fs::create_dir_all(launch.home_dir.join("Library").join("Caches"));
    let _ = fs::create_dir_all(&launch.cfg_dir);
    let _ = fs::create_dir_all(&launch.data_dir);
    let _ = fs::create_dir_all(&launch.cache_dir);
    let _ = fs::create_dir_all(&launch.user_data_dir);
    let _ = fs::remove_file(&launch.ready_file);

    let mut cmd = Command::new(&app.binary_path);
    cmd.args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in &launch.envs {
        cmd.env(key, value);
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
    let mut next_window_probe = t0 + window_probe_interval;
    let mut window_probe_enabled = !ready_only && native_window_probe_possible();

    let mut startup_ms: Option<f64> = None;
    let mut readiness_signal = "unverified-timeout";

    while t0.elapsed() < timeout {
        // Fast syscall-only check: zero subprocess spawning while polling SHALE_BENCH_READY_FILE.
        if launch.ready_file.exists() {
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

        let now = Instant::now();
        if window_probe_enabled && now >= next_window_probe {
            match check_native_window_mapped(root_pid) {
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
            }
        }

        thread::sleep(Duration::from_millis(2));
    }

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
        startup_ms,
        tree_rss_kb: tree_mem.tree_rss_kb,
        tree_pss_kb: tree_mem.tree_pss_kb,
        process_count: tree_mem.process_count,
        notes,
    })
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

fn check_native_window_mapped(root_pid: u32) -> WindowProbeOutcome {
    #[cfg(target_os = "macos")]
    {
        let pids = collect_process_tree_pids(root_pid);
        check_macos_window_mapped(&pids)
    }
    #[cfg(target_os = "windows")]
    {
        let pids = collect_process_tree_pids(root_pid);
        check_windows_hwnd_mapped(&pids)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let pids = collect_process_tree_pids(root_pid);
        check_x11_window_mapped(&pids)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn check_x11_window_mapped(pids: &[u32]) -> WindowProbeOutcome {
    if std::env::var_os("DISPLAY").is_none() || pids.is_empty() {
        return WindowProbeOutcome::Unavailable;
    }
    let out = match Command::new("xprop")
        .args(["-root", "_NET_CLIENT_LIST"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) => o,
        Err(err) if err.kind() == ErrorKind::NotFound => return WindowProbeOutcome::Unavailable,
        Err(_) => return WindowProbeOutcome::NotMapped,
    };
    if !out.status.success() {
        return WindowProbeOutcome::NotMapped;
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let Some((_, ids_part)) = listing.split_once('#') else {
        return WindowProbeOutcome::NotMapped;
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
            return WindowProbeOutcome::Mapped("x11-window-mapped");
        }
    }
    WindowProbeOutcome::NotMapped
}

#[cfg(target_os = "macos")]
fn check_macos_window_mapped(pids: &[u32]) -> WindowProbeOutcome {
    if pids.is_empty() {
        return WindowProbeOutcome::NotMapped;
    }
    let script = "tell application \"System Events\" to get unix id of (every process whose (count of windows) > 0)";
    let out = match Command::new("osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) => o,
        Err(err) if err.kind() == ErrorKind::NotFound => return WindowProbeOutcome::Unavailable,
        Err(_) => return WindowProbeOutcome::NotMapped,
    };
    if !out.status.success() {
        return WindowProbeOutcome::NotMapped;
    }
    let text = String::from_utf8_lossy(&out.stdout);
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
fn check_windows_hwnd_mapped(pids: &[u32]) -> WindowProbeOutcome {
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
    let out = match Command::new("powershell")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) => o,
        Err(err) if err.kind() == ErrorKind::NotFound => match Command::new("pwsh")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(e2) if e2.kind() == ErrorKind::NotFound => {
                return WindowProbeOutcome::Unavailable;
            }
            Err(_) => return WindowProbeOutcome::NotMapped,
        },
        Err(_) => return WindowProbeOutcome::NotMapped,
    };
    if !out.status.success() {
        return WindowProbeOutcome::NotMapped;
    }
    let count = String::from_utf8_lossy(&out.stdout)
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
                "| **{}** | {} | {} | {} | {:.2} | {:.2} | {} | {:.0} |",
                s.info.name,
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
}
