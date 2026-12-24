//! Finds the built programs and measures the size of the release.

use std::fs;
use std::io::{self, BufReader, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::{Compression, write::GzEncoder};

use crate::budgets::{GateMeasurement, GateStatus};
use crate::stats::SummaryStats;

use super::CiRunConfig;

/// Resolves the `shale-bench` executable used to spawn Gate 3's isolated
/// `working-set-probe` child process.
///
/// Resolution order:
/// 1. Explicit path (`CiRunConfig::bench_binary_path`).
/// 2. `SHALE_BENCH_BIN` environment variable.
/// 3. `std::env::current_exe()` when it is `shale-bench` (or accepts `working-set-probe`).
/// 4. Sibling/ancestor `shale-bench(.exe)` relative to `current_exe()`.
/// 5. `CARGO_TARGET_DIR/{debug,release}` and `target/{debug,release}`.
#[must_use]
pub fn resolve_bench_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    let env_bin = std::env::var_os("SHALE_BENCH_BIN").map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);

    resolve_bench_binary_with(
        explicit,
        env_bin.as_deref(),
        current_exe.as_deref(),
        cargo_target_dir.as_deref(),
        std::env::consts::EXE_SUFFIX,
        exe_accepts_working_set_probe,
    )
}

fn exe_accepts_working_set_probe(exe: &Path) -> bool {
    let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if stem.eq_ignore_ascii_case("shale-bench") {
        return true;
    }
    if !stem.to_ascii_lowercase().starts_with("shale-bench") {
        return false;
    }
    Command::new(exe)
        .args(["working-set-probe", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()
        .is_some_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("working-set-probe")
        })
}

pub(super) fn resolve_bench_binary_with<F>(
    explicit: Option<&Path>,
    env_bin: Option<&Path>,
    current_exe: Option<&Path>,
    cargo_target_dir: Option<&Path>,
    exe_suffix: &str,
    accepts_probe: F,
) -> Option<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    if let Some(path) = explicit
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }

    if let Some(path) = env_bin
        && !path.as_os_str().is_empty()
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }

    let bin_name = format!("shale-bench{exe_suffix}");
    if let Some(exe) = current_exe {
        if exe.is_file() && accepts_probe(exe) {
            return Some(exe.to_path_buf());
        }
        // Walk up ancestors of `current_exe` (up to 6 levels) so both legacy
        // `target/<profile>/deps/<test>` and Cargo build-dir
        // `target/<profile>/build/<pkg>/<hash>/out/<test>` layouts find
        // `target/<profile>/shale-bench(.exe)`.
        let mut cursor = exe.parent();
        for _ in 0..6 {
            let Some(dir) = cursor else {
                break;
            };
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
            cursor = dir.parent();
        }
    }

    let profiles: [&str; 2] = if cfg!(debug_assertions) {
        ["debug", "release"]
    } else {
        ["release", "debug"]
    };

    if let Some(target_dir) = cargo_target_dir {
        for profile in profiles {
            let candidate = target_dir.join(profile).join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    for profile in profiles {
        let candidate = PathBuf::from("target").join(profile).join(&bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

struct ByteCounter(u64);

impl IoWrite for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn measure_gzip_best_bytes(path: &Path) -> io::Result<u64> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut encoder = GzEncoder::new(ByteCounter(0), Compression::best());
    io::copy(&mut reader, &mut encoder)?;
    let counter = encoder.finish()?;
    Ok(counter.0)
}

pub(super) fn bench_release_binary_size(config: &CiRunConfig) -> GateMeasurement {
    let resolved = resolve_release_binary_path(config.binary_path.as_deref());
    let limit_mb = (config.budgets.release_binary_max_bytes as f64) / 1_000_000.0;
    let raw_limit_mb = (config.budgets.release_binary_raw_max_bytes as f64) / 1_000_000.0;
    let budget_label = format!("< {limit_mb:.1} MB gzip-9 (< {raw_limit_mb:.0} MB raw)");

    if let Some(path) = resolved
        && let Ok(meta) = fs::metadata(&path)
        && let Ok(compressed_bytes) = measure_gzip_best_bytes(&path)
    {
        let raw_bytes = meta.len();
        let compressed_mb = (compressed_bytes as f64) / 1_000_000.0;
        let compressed_mib = (compressed_bytes as f64) / (1_024.0 * 1_024.0);
        let raw_mb = (raw_bytes as f64) / 1_000_000.0;
        let raw_mib = (raw_bytes as f64) / (1_024.0 * 1_024.0);
        let compressed_headroom_mb = limit_mb - compressed_mb;
        let compressed_headroom_pct = if limit_mb > 0.0 {
            (compressed_headroom_mb / limit_mb) * 100.0
        } else {
            0.0
        };
        let raw_headroom_mb = raw_limit_mb - raw_mb;
        let raw_headroom_pct = if raw_limit_mb > 0.0 {
            (raw_headroom_mb / raw_limit_mb) * 100.0
        } else {
            0.0
        };
        let status = if compressed_bytes < config.budgets.release_binary_max_bytes
            && raw_bytes < config.budgets.release_binary_raw_max_bytes
        {
            GateStatus::Pass
        } else {
            GateStatus::Fail
        };
        return GateMeasurement {
            gate_id: "gate5_release_binary_size".to_owned(),
            title: "Release Download Size (gzip-9)".to_owned(),
            workload: format!("`{}`", path.display()),
            unit: "MB".to_owned(),
            budget_label,
            budget_limit: limit_mb,
            stats: Some(SummaryStats::single(compressed_mb)),
            status,
            notes: format!(
                "{compressed_bytes} B compressed ({compressed_mb:.2} MB / {compressed_mib:.2} MiB, headroom {compressed_headroom_mb:+.2} MB / {compressed_headroom_pct:.1}%); {raw_bytes} B raw ({raw_mb:.2} MB / {raw_mib:.2} MiB, headroom {raw_headroom_mb:+.2} MB / {raw_headroom_pct:.1}%)"
            ),
        };
    }

    let status = if config.require_binary {
        GateStatus::Fail
    } else {
        GateStatus::Skipped
    };

    GateMeasurement {
        gate_id: "gate5_release_binary_size".to_owned(),
        title: "Release Download Size (gzip-9)".to_owned(),
        workload: format!("`target/release/shale{}`", std::env::consts::EXE_SUFFIX),
        unit: "MB".to_owned(),
        budget_label,
        budget_limit: limit_mb,
        stats: None,
        status,
        notes: "release binary not present yet; build `cargo build --release -p shale-app` or pass `--binary <path>`".to_owned(),
    }
}

/// Builds candidate release binary paths for `shale` / `shale-app` with platform `exe_suffix`.
#[must_use]
pub fn release_binary_candidates(cargo_target_dir: Option<&str>, exe_suffix: &str) -> Vec<PathBuf> {
    let shale_bin = format!("shale{exe_suffix}");
    let shale_app_bin = format!("shale-app{exe_suffix}");
    let mut candidates = Vec::new();
    if let Some(target_dir) = cargo_target_dir {
        let base = PathBuf::from(target_dir);
        candidates.push(base.join("release").join(&shale_bin));
        candidates.push(base.join("release").join(&shale_app_bin));
    }
    candidates.push(PathBuf::from("target").join("release").join(&shale_bin));
    candidates.push(PathBuf::from("target").join("release").join(&shale_app_bin));
    candidates
}

pub(crate) fn resolve_release_binary_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }

    let target_dir = std::env::var("CARGO_TARGET_DIR").ok();
    release_binary_candidates(target_dir.as_deref(), std::env::consts::EXE_SUFFIX)
        .into_iter()
        .find(|p| p.is_file())
}
