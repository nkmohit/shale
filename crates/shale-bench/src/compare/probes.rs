//! OS page-cache dropping and native window readiness probes across Linux, macOS, and Windows.

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::io::ErrorKind;
use std::process::{Command, Stdio};

use anyhow::{Result, bail};

use crate::hardware::collect_process_tree_pids;

use super::{CacheDropOutcome, CacheDropPolicy};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowProbeOutcome {
    Mapped(&'static str),
    NotMapped,
    Unavailable,
}

pub(super) fn ready_file_expected(app_name: &str, extra_args: &[String]) -> bool {
    app_name.eq_ignore_ascii_case("shale")
        || extra_args
            .iter()
            .any(|a| a.contains("SHALE_BENCH_READY_FILE"))
}

pub(super) fn native_window_probe_possible() -> bool {
    if cfg!(target_os = "macos") || cfg!(target_os = "windows") {
        true
    } else {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
    }
}

pub(super) fn check_native_window_mapped(root_pid: u32) -> WindowProbeOutcome {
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
    let xprop_available = match Command::new("xprop")
        .args(["-root", "_NET_CLIENT_LIST"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => {
            let listing = String::from_utf8_lossy(&out.stdout);
            if let Some((_, ids_part)) = listing.split_once('#') {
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
            }
            true
        }
        Ok(_) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(_) => true,
    };

    // Fallback for bare Xvfb sessions (no EWMH window manager populating _NET_CLIENT_LIST)
    // or environments without x11-utils (`xprop`): probe visible windows via `xdotool`.
    let mut xdotool_available = false;
    for &pid in pids {
        match Command::new("xdotool")
            .args(["search", "--onlyvisible", "--pid", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) => {
                xdotool_available = true;
                if out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                    return WindowProbeOutcome::Mapped("x11-window-mapped");
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(_) => {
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
