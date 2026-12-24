//! Drops the page cache, and checks whether a window is on the screen.

#[cfg(target_os = "linux")]
use std::fs;
use std::process::Command;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Stdio;
use std::time::Instant;

use anyhow::{Result, bail};

use crate::hardware::{collect_proc_fs_tree_pids, parse_process_tree_pids, process_table_queries};

use super::harness::{TimedCommandOutcome, run_command_with_deadline};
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
    TimedOut,
    Aborted,
}

pub(super) fn native_window_probe_possible() -> bool {
    if cfg!(target_os = "macos") || cfg!(target_os = "windows") {
        true
    } else {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
    }
}

pub(super) fn check_native_window_mapped(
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
pub(super) fn query_process_tree_pids(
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
pub(super) const MACOS_WINDOW_PROBE_SCRIPT: &str = "tell application \"System Events\" to get unix id of (every process whose (count of windows) > 0)";

#[cfg(any(target_os = "macos", test))]
pub(super) fn macos_window_probe_command() -> Command {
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
pub(super) fn check_macos_window_mapped_with_command(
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
pub(super) fn parse_macos_window_probe_stdout(stdout: &[u8], pids: &[u32]) -> WindowProbeOutcome {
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
