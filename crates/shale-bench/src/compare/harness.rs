//! Runs each app and measures its start and memory.

use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use tempfile::TempDir;

use crate::hardware::{HardwareInfo, sample_process_tree_memory, terminate_process_tree};
use crate::stats::SummaryStats;

use super::probes::{
    WindowProbeOutcome, attempt_drop_os_page_cache, check_native_window_mapped,
    native_window_probe_possible,
};
use super::staging::{
    StagedProfileFiles, build_isolated_launch_spec, ensure_profile_dirs, prepare_dataset,
    stage_profile_dataset,
};
use super::targets::resolve_app_binary;
use super::{
    AppComparisonSummary, CacheDropOutcome, CacheDropPolicy, CompareConfig, CompareReport,
    CompareRunRow, IsolatedLaunchSpec, LaunchPhase, PhaseComparisonStats, ProfileDatasetStatus,
    ResolvedAppInfo,
};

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

                let row = execute_single_app_run(SingleAppRunParams {
                    hardware: &hardware,
                    app: &app_info,
                    phase,
                    run_index: run_idx,
                    launch: &launch,
                    staged: &staged,
                    cache_drop,
                    settle_ms: config.settle_ms,
                    startup_timeout_ms: config.startup_timeout_ms,
                })?;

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct StartupWaitResult {
    pub(super) startup_ms: Option<f64>,
    pub(super) readiness_signal: &'static str,
}

#[derive(Debug)]
pub(super) enum TimedCommandOutcome {
    Completed { status: ExitStatus, stdout: Vec<u8> },
    NotFound,
    TimedOut,
    Aborted,
    SpawnFailed,
}

/// What one launch of an app needs.
struct SingleAppRunParams<'a> {
    hardware: &'a HardwareInfo,
    app: &'a ResolvedAppInfo,
    phase: LaunchPhase,
    run_index: usize,
    launch: &'a IsolatedLaunchSpec,
    staged: &'a StagedProfileFiles,
    cache_drop: CacheDropOutcome,
    settle_ms: u64,
    startup_timeout_ms: u64,
}

fn execute_single_app_run(params: SingleAppRunParams<'_>) -> Result<CompareRunRow> {
    let SingleAppRunParams {
        hardware,
        app,
        phase,
        run_index,
        launch,
        staged,
        cache_drop,
        settle_ms,
        startup_timeout_ms,
    } = params;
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
        &mut child,
        check_native_window_mapped,
        StartupWaitParams {
            app,
            phase,
            run_index,
            ready_file: &launch.ready_file,
            t0,
            timeout,
            window_probe_enabled,
            window_probe_interval,
        },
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

/// How long and in which way to wait for the first window of an app.
pub(super) struct StartupWaitParams<'a> {
    pub(super) app: &'a ResolvedAppInfo,
    pub(super) phase: LaunchPhase,
    pub(super) run_index: usize,
    pub(super) ready_file: &'a Path,
    pub(super) t0: Instant,
    pub(super) timeout: Duration,
    pub(super) window_probe_enabled: bool,
    pub(super) window_probe_interval: Duration,
}

pub(super) fn wait_for_startup_readiness<F>(
    child: &mut Child,
    mut probe_window: F,
    params: StartupWaitParams<'_>,
) -> Result<StartupWaitResult>
where
    F: FnMut(u32, Instant, &mut dyn FnMut() -> bool) -> WindowProbeOutcome,
{
    let StartupWaitParams {
        app,
        phase,
        run_index,
        ready_file,
        t0,
        timeout,
        mut window_probe_enabled,
        window_probe_interval,
    } = params;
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
pub(super) fn run_command_with_deadline(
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

pub(super) fn ready_file_expected(app_name: &str, extra_args: &[String]) -> bool {
    app_name.eq_ignore_ascii_case("shale")
        || extra_args
            .iter()
            .any(|a| a.contains("SHALE_BENCH_READY_FILE"))
}
