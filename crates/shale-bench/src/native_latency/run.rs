//! Prepares a database, starts the app and reads its capture.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use shale_ui::{NATIVE_LATENCY_SCHEMA_VERSION, NativeLatencyCapture};
use tempfile::TempDir;

use crate::budgets::DesktopBudgets;
use crate::compare::copy_sqlite_with_sidecars;
use crate::hardware::{HardwareInfo, has_display_server, terminate_process_tree};
use crate::runner::resolve_release_binary_path;
use crate::seed::{SeedConfig, seed_sqlite_database};
use crate::ui_gates::read_log_tail;

use super::evaluate::evaluate_native_latency_capture;
use super::{
    NativeLatencyHarnessConfig, NativeLatencyReport, SHALE_BENCH_LATENCY_CONFIG_ENV,
    SHALE_BENCH_LATENCY_OUT_ENV, SHALE_BENCH_READY_FILE_ENV,
};

/// Seeds conversations without side branches. The probe waits for `min_messages` on the active
/// path, and a branched conversation keeps a quarter of its messages off that path.
pub(super) fn native_latency_seed_config(config: &NativeLatencyHarnessConfig) -> SeedConfig {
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
pub(super) fn stage_database(
    config: &NativeLatencyHarnessConfig,
    data_dir: &Path,
) -> Result<PathBuf> {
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
