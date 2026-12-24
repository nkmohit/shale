//! Host hardware disclosure and full child-process tree RSS/PSS sampling.
//!
//! Supports Linux `/proc` inspection (`VmRSS` + `smaps_rollup` `Pss` across
//! arbitrary child process trees), macOS/Unix `ps` fallbacks, and Windows
//! PowerShell/CIM working-set inspection + `taskkill /T /F /PID` teardown.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
#[cfg(not(target_os = "windows"))]
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
#[cfg(not(target_os = "windows"))]
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};

/// Prints `ProcessId ParentProcessId WorkingSetSizeBytes` for every process.
#[cfg(target_os = "windows")]
const WINDOWS_PROCESS_TABLE_SCRIPT: &str = "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId) $($_.WorkingSetSize)\" }";

/// Prints `pid ppid rss_kb` for every process.
#[cfg(not(target_os = "windows"))]
const PS_PROCESS_TABLE_ARGS: [&str; 2] = ["-eo", "pid=,ppid=,rss="];

/// Disclosed hardware, operating system, graphics environment, and toolchain metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub timestamp_utc: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub cpu_model: String,
    pub logical_cores: usize,
    /// Total installed physical RAM in MiB (`bytes / 1_048_576`).
    pub total_ram_mb: u64,
    pub gpu_and_display: String,
    pub rustc_version: String,
    pub build_profile: String,
}

impl HardwareInfo {
    /// Collects real hardware, OS, display/GPU, and Rust compiler metadata from the host.
    #[must_use]
    pub fn detect() -> Self {
        let timestamp_utc = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let arch = std::env::consts::ARCH.to_owned();
        let logical_cores = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        #[cfg(target_os = "windows")]
        let (os, kernel, cpu_model, total_ram_mb, gpu_and_display) = {
            let win = detect_windows_hardware();
            (
                win.os.unwrap_or_else(|| "Windows".to_owned()),
                win.kernel.unwrap_or_else(|| "Windows NT".to_owned()),
                win.cpu_model
                    .or_else(|| {
                        std::env::var("PROCESSOR_IDENTIFIER")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or_else(|| format!("{arch} CPU")),
                win.total_ram_mib,
                win.gpu_and_display
                    .unwrap_or_else(|| "DirectX / DWM (Windows)".to_owned()),
            )
        };

        #[cfg(not(target_os = "windows"))]
        let (os, kernel, cpu_model, total_ram_mb, gpu_and_display) = (
            detect_os_name(),
            detect_kernel_version(),
            detect_cpu_model(),
            detect_total_ram_mb(),
            detect_gpu_and_display(),
        );

        let rustc_version = run_command_trimmed("rustc", &["--version"])
            .unwrap_or_else(|| "rustc (unknown)".to_owned());
        let build_profile = if cfg!(debug_assertions) {
            "debug".to_owned()
        } else {
            "release".to_owned()
        };

        Self {
            timestamp_utc,
            os,
            kernel,
            arch,
            cpu_model,
            logical_cores,
            total_ram_mb,
            gpu_and_display,
            rustc_version,
            build_profile,
        }
    }

    /// Compact CPU descriptor combining model name and logical core count.
    #[must_use]
    pub fn cpu_summary(&self) -> String {
        format!("{} ({} logical cores)", self.cpu_model, self.logical_cores)
    }
}

/// Aggregated physical memory footprint across a root process and all of its descendants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessTreeMemory {
    /// Root PID of the inspected process tree.
    pub root_pid: u32,
    /// Sum of resident set size (`VmRSS` / `rss` / Windows `WorkingSetSize`) in KiB across the tree.
    pub tree_rss_kb: u64,
    /// Sum of proportional set size (`Pss` from `/proc/<pid>/smaps_rollup`) in KiB when supported.
    pub tree_pss_kb: Option<u64>,
    /// Count of live processes included in the tree snapshot (main + helper/renderer/GPU children).
    pub process_count: usize,
    /// Ordered list of PIDs discovered in the tree starting with `root_pid`.
    pub pids: Vec<u32>,
}

/// Parsed fields returned by a single-shot Windows CIM hardware disclosure query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsHardwareFields {
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub cpu_model: Option<String>,
    pub total_ram_mib: u64,
    pub gpu_and_display: Option<String>,
}

/// Samples the current process's resident set size (RSS) in bytes using native
/// in-process OS APIs without spawning subprocesses:
/// - Linux: `/proc/self/status` (`VmRSS`) with `/proc/self/statm` fallback using real OS page size.
/// - macOS: Mach `task_info(MACH_TASK_BASIC_INFO)`.
/// - Windows: `K32GetProcessMemoryInfo` via `kernel32.dll`.
#[must_use]
pub fn current_process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        sample_linux_self_rss_bytes()
    }
    #[cfg(target_os = "macos")]
    {
        sample_macos_self_rss_bytes()
    }
    #[cfg(target_os = "windows")]
    {
        sample_windows_self_rss_bytes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn query_os_page_size() -> u64 {
    use std::sync::OnceLock;
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        unsafe extern "C" {
            fn getpagesize() -> std::ffi::c_int;
        }
        // SAFETY: `getpagesize` takes no parameters and returns the kernel's
        // page size in bytes as a positive C `int`.
        let size = unsafe { getpagesize() };
        u64::try_from(size).ok().filter(|&n| n > 0).unwrap_or(4096)
    })
}

#[cfg(target_os = "linux")]
fn sample_linux_self_rss_bytes() -> Option<u64> {
    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(kb) = parse_status_vm_rss_kb(&status)
    {
        return Some(kb.saturating_mul(1024));
    }
    let statm = fs::read_to_string("/proc/self/statm").ok()?;
    parse_proc_statm_rss_bytes(&statm, query_os_page_size())
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_statm_rss_bytes(contents: &str, page_size: u64) -> Option<u64> {
    if page_size == 0 {
        return None;
    }
    let mut fields = contents.split_whitespace();
    let _size = fields.next()?;
    let resident_pages = fields.next()?.parse::<u64>().ok()?;
    if resident_pages == 0 {
        return None;
    }
    Some(resident_pages.saturating_mul(page_size))
}

#[cfg(any(target_os = "macos", test))]
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)]
struct MachTaskBasicInfo {
    virtual_size: u64,
    resident_size: u64,
    resident_size_max: u64,
    user_time: [i32; 2],
    system_time: [i32; 2],
    policy: i32,
    suspend_count: i32,
}

#[cfg(target_os = "macos")]
fn sample_macos_self_rss_bytes() -> Option<u64> {
    const MACH_TASK_BASIC_INFO: u32 = 20;
    const KERN_SUCCESS: i32 = 0;

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_info(
            target_task: u32,
            flavor: u32,
            task_info_out: *mut i32,
            task_info_out_cnt: *mut u32,
        ) -> i32;
    }

    let mut info = MachTaskBasicInfo::default();
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<u32>()) as u32;

    // SAFETY: `info` matches XNU's `mach_task_basic_info` ABI and `count`
    // specifies its exact `natural_t` (u32) word length.
    let kr = unsafe {
        task_info(
            mach_task_self_,
            MACH_TASK_BASIC_INFO,
            (&raw mut info).cast::<i32>(),
            &raw mut count,
        )
    };
    if kr == KERN_SUCCESS && info.resident_size > 0 {
        Some(info.resident_size)
    } else {
        None
    }
}

#[cfg(any(target_os = "windows", test))]
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)]
struct WinProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[cfg(target_os = "windows")]
fn sample_windows_self_rss_bytes() -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            ppsmemcounters: *mut WinProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let cb = u32::try_from(std::mem::size_of::<WinProcessMemoryCounters>()).ok()?;
    let mut counters = WinProcessMemoryCounters {
        cb,
        ..WinProcessMemoryCounters::default()
    };

    // SAFETY: `GetCurrentProcess` returns the valid pseudo-handle for the
    // current process, `counters` matches Win32 `PROCESS_MEMORY_COUNTERS`, and
    // `cb` matches its exact byte size.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, cb) };
    if ok != 0 && counters.working_set_size > 0 {
        Some(counters.working_set_size as u64)
    } else {
        None
    }
}

/// Reads the current benchmark process's own resident set size (`VmRSS` / `WorkingSet64`) in KiB.
#[must_use]
pub fn read_self_rss_kb() -> Option<u64> {
    if let Some(bytes) = current_process_rss_bytes() {
        return Some(bytes / 1024);
    }
    #[cfg(target_os = "windows")]
    {
        sample_windows_self_rss_kb(std::process::id())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let pid_str = std::process::id().to_string();
        let out = run_command_trimmed("ps", &["-o", "rss=", "-p", &pid_str])?;
        out.trim().parse::<u64>().ok()
    }
}

/// Reads the current benchmark process's own `Pss` in KiB on Linux via `/proc/self/smaps_rollup`.
#[must_use]
pub fn read_self_pss_kb() -> Option<u64> {
    let smaps = fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    parse_smaps_pss_kb(&smaps)
}

/// Walks the entire child-process tree rooted at `root_pid` and sums resident memory in KiB
/// (plus Linux `PSS` when available).
#[must_use]
pub fn sample_process_tree_memory(root_pid: u32) -> ProcessTreeMemory {
    #[cfg(target_os = "windows")]
    {
        sample_windows_cim_tree(root_pid).unwrap_or(ProcessTreeMemory {
            root_pid,
            tree_rss_kb: 0,
            tree_pss_kb: None,
            process_count: 0,
            pids: Vec::new(),
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        if Path::new("/proc").is_dir()
            && let Some(sample) = sample_linux_proc_tree(root_pid)
        {
            return sample;
        }
        sample_ps_fallback_tree(root_pid).unwrap_or(ProcessTreeMemory {
            root_pid,
            tree_rss_kb: 0,
            tree_pss_kb: None,
            process_count: 0,
            pids: Vec::new(),
        })
    }
}

/// Collects live PIDs in the process tree rooted at `root_pid` from `/proc`, without spawning a
/// subprocess or reading per-process memory maps (`status`/`smaps_rollup`).
///
/// Returns `None` on hosts without `/proc`; callers then run [`process_table_queries`].
pub(crate) fn collect_proc_fs_tree_pids(root_pid: u32) -> Option<Vec<u32>> {
    #[cfg(target_os = "windows")]
    {
        let _ = root_pid;
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        if !Path::new("/proc").is_dir() {
            return None;
        }
        collect_linux_proc_tree_pids(root_pid)
    }
}

/// Commands that print the host process table, in order of preference. They are returned
/// unspawned so that latency-sensitive callers can bound them with their own deadline.
pub(crate) fn process_table_queries() -> Vec<Command> {
    #[cfg(target_os = "windows")]
    {
        ["powershell", "pwsh"]
            .into_iter()
            .map(|shell| {
                let mut cmd = Command::new(shell);
                cmd.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    WINDOWS_PROCESS_TABLE_SCRIPT,
                ]);
                cmd
            })
            .collect()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut cmd = Command::new("ps");
        cmd.args(PS_PROCESS_TABLE_ARGS);
        vec![cmd]
    }
}

/// Extracts the process tree rooted at `root_pid` from [`process_table_queries`] output.
///
/// Only the leading `pid ppid` columns matter here, so the `ps` parser also accepts the Windows
/// table, whose third column is in bytes rather than KiB.
pub(crate) fn parse_process_tree_pids(root_pid: u32, table: &str) -> Vec<u32> {
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut live_pids: HashSet<u32> = HashSet::new();
    for (pid, ppid, _) in parse_ps_table(table) {
        live_pids.insert(pid);
        children_map.entry(ppid).or_default().push(pid);
    }
    collect_descendant_pids(root_pid, &children_map, &live_pids)
}

/// Parses `(pid, ppid)` from Linux `/proc/<pid>/stat` contents.
///
/// Handles process command names (`comm`) containing spaces or nested parentheses
/// by matching from the first `'('` to the final `')'`.
#[must_use]
pub fn parse_proc_stat_ppid(stat_contents: &str) -> Option<(u32, u32)> {
    let open = stat_contents.find('(')?;
    let close = stat_contents.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid_str = stat_contents[..open].trim();
    let pid = pid_str.parse::<u32>().ok()?;
    let after_comm = stat_contents.get(close + 1..)?.trim_start();
    // Fields after `(comm)`: state (0), ppid (1), pgrp (2), ...
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    Some((pid, ppid))
}

/// Parses cumulative `utime + stime` CPU clock ticks from Linux `/proc/<pid>/stat`.
///
/// Fields after `(comm)` are 0-indexed as: `state` (0), `ppid` (1), ..., `utime` (11), `stime` (12).
#[must_use]
pub fn parse_proc_stat_cpu_ticks(stat_contents: &str) -> Option<u64> {
    let close = stat_contents.rfind(')')?;
    let after_comm = stat_contents.get(close + 1..)?.trim_start();
    let mut fields = after_comm.split_whitespace();
    let utime = fields.nth(11)?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    Some(utime.saturating_add(stime))
}

/// Parses `ps` CPU time strings (`MM:SS`, `MM:SS.ff`, `HH:MM:SS`, `DD-HH:MM:SS`) into seconds.
#[must_use]
pub fn parse_ps_cputime_secs(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (days, rest) = match trimmed.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r),
        None => (0.0, trimmed),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let (hours, mins, secs) = match parts.as_slice() {
        [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        [h, m, s] => (
            h.parse::<f64>().ok()?,
            m.parse::<f64>().ok()?,
            s.parse::<f64>().ok()?,
        ),
        _ => return None,
    };
    if !days.is_finite() || !hours.is_finite() || !mins.is_finite() || !secs.is_finite() {
        return None;
    }
    Some(days * 86_400.0 + hours * 3_600.0 + mins * 60.0 + secs)
}

/// Parses Windows CIM `Win32_Process` rows (`ProcessId ParentProcessId KernelModeTime UserModeTime`,
/// where times are in 100-nanosecond ticks) into `(pid, ppid, total_cpu_secs)`.
#[must_use]
pub fn parse_windows_process_cpu_table(cim_output: &str) -> Vec<(u32, u32, f64)> {
    let mut rows = Vec::new();
    for line in cim_output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(ppid_s), Some(kernel_s), Some(user_s)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(pid), Ok(ppid), Ok(kernel_100ns), Ok(user_100ns)) = (
            pid_s.parse::<u32>(),
            ppid_s.parse::<u32>(),
            kernel_s.parse::<u64>(),
            user_s.parse::<u64>(),
        ) {
            let total_secs = (kernel_100ns.saturating_add(user_100ns) as f64) / 10_000_000.0;
            rows.push((pid, ppid, total_secs));
        }
    }
    rows
}

/// Samples cumulative CPU time in seconds (user + kernel) across the entire process tree
/// rooted at `root_pid`.
#[must_use]
pub fn sample_process_tree_cpu_secs(root_pid: u32) -> Option<f64> {
    #[cfg(target_os = "windows")]
    {
        sample_windows_cim_tree_cpu_secs(root_pid)
    }
    #[cfg(not(target_os = "windows"))]
    {
        if Path::new("/proc").is_dir()
            && let Some(secs) = sample_linux_proc_tree_cpu_secs(root_pid)
        {
            return Some(secs);
        }
        sample_ps_fallback_tree_cpu_secs(root_pid)
    }
}

/// Returns `true` when the environment uses a software Vulkan/OpenGL rasterizer (e.g., Lavapipe
/// under Xvfb) rather than a hardware GPU.
#[must_use]
pub fn is_software_rasterizer_env(gpu_and_display: &str) -> bool {
    if let Ok(vk_icd) = std::env::var("VK_ICD_FILENAMES") {
        let lower = vk_icd.to_ascii_lowercase();
        if lower.contains("lvp_icd") || lower.contains("lavapipe") {
            return true;
        }
    }
    let lower = gpu_and_display.to_ascii_lowercase();
    lower.contains("lavapipe")
        || lower.contains("llvmpipe")
        || lower.contains("software vulkan")
        || lower.contains("swiftshader")
}

/// Returns `true` when a GUI display server is available to map windows on the current host.
#[must_use]
pub fn has_display_server() -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        true
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
}

/// Parses `VmRSS` in KiB from Linux `/proc/<pid>/status` contents.
#[must_use]
pub fn parse_status_vm_rss_kb(status_contents: &str) -> Option<u64> {
    for line in status_contents.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let num_str = rest.split_whitespace().next()?;
            return num_str.parse::<u64>().ok();
        }
    }
    None
}

/// Parses `Pss` in KiB from Linux `/proc/<pid>/smaps_rollup` contents.
#[must_use]
pub fn parse_smaps_pss_kb(smaps_contents: &str) -> Option<u64> {
    for line in smaps_contents.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            let num_str = rest.split_whitespace().next()?;
            return num_str.parse::<u64>().ok();
        }
    }
    None
}

/// Parses `ps -eo pid=,ppid=,rss=` tabular output into `(pid, ppid, rss_kb)` rows.
#[must_use]
pub fn parse_ps_table(ps_output: &str) -> Vec<(u32, u32, u64)> {
    let mut rows = Vec::new();
    for line in ps_output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(ppid_s), Some(rss_s)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(pid), Ok(ppid), Ok(rss)) = (
            pid_s.parse::<u32>(),
            ppid_s.parse::<u32>(),
            rss_s.parse::<u64>(),
        ) {
            rows.push((pid, ppid, rss));
        }
    }
    rows
}

/// Parses a Windows `WorkingSet64` byte count string into KiB (`bytes / 1024`).
#[must_use]
pub fn parse_windows_working_set_kb(raw: &str) -> Option<u64> {
    let token = raw.split_whitespace().next()?;
    let bytes = token.parse::<u64>().ok()?;
    (bytes > 0).then_some((bytes / 1_024).max(1))
}

/// Parses whitespace-delimited Windows CIM `Win32_Process` rows (`ProcessId ParentProcessId WorkingSetSizeBytes`)
/// into `(pid, ppid, rss_kb)` tuples.
#[must_use]
pub fn parse_windows_process_table(cim_output: &str) -> Vec<(u32, u32, u64)> {
    let mut rows = Vec::new();
    for line in cim_output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(ppid_s), Some(bytes_s)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(pid), Ok(ppid), Ok(ws_bytes)) = (
            pid_s.parse::<u32>(),
            ppid_s.parse::<u32>(),
            bytes_s.parse::<u64>(),
        ) {
            rows.push((pid, ppid, ws_bytes / 1_024));
        }
    }
    rows
}

/// Parses key=value lines emitted by the single-shot Windows CIM hardware disclosure query.
#[must_use]
pub fn parse_windows_hardware_kv(output: &str) -> WindowsHardwareFields {
    let mut fields = WindowsHardwareFields::default();
    for line in output.lines() {
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let val = raw_val.trim();
        if val.is_empty() {
            continue;
        }
        match key.trim() {
            "OS" => fields.os = Some(val.to_owned()),
            "KERNEL" => fields.kernel = Some(val.to_owned()),
            "CPU" => fields.cpu_model = Some(val.to_owned()),
            "RAM_BYTES" => {
                if let Ok(bytes) = val.parse::<u64>() {
                    fields.total_ram_mib = bytes / (1_024 * 1_024);
                }
            }
            "GPU" => {
                fields.gpu_and_display = Some(format!("{val} (DirectX / DWM)"));
            }
            _ => {}
        }
    }
    fields
}

/// Collects `root_pid` and all transitive descendants in breadth-first order.
#[must_use]
pub fn collect_descendant_pids(
    root_pid: u32,
    children_map: &HashMap<u32, Vec<u32>>,
    live_pids: &HashSet<u32>,
) -> Vec<u32> {
    if !live_pids.contains(&root_pid) {
        return Vec::new();
    }
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut ordered = Vec::new();

    visited.insert(root_pid);
    queue.push_back(root_pid);

    while let Some(pid) = queue.pop_front() {
        ordered.push(pid);
        if let Some(kids) = children_map.get(&pid) {
            let mut sorted_kids = kids.clone();
            sorted_kids.sort_unstable();
            for child in sorted_kids {
                if live_pids.contains(&child) && visited.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }
    ordered
}

/// Terminates an entire process tree (children and root).
///
/// - On Windows: executes `taskkill /T /F /PID <root_pid>` and cleans up any remaining descendants.
/// - On Unix: signals descendants in reverse BFS order with `SIGTERM`, waits up to 300 ms,
///   then issues `SIGKILL` to survivors.
pub fn terminate_process_tree(root_pid: u32) {
    #[cfg(target_os = "windows")]
    {
        let snapshot = sample_process_tree_memory(root_pid);
        let root_str = root_pid.to_string();
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &root_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        // Ensure any previously-observed descendants that detached before root exit are also gone.
        for &pid in snapshot.pids.iter().rev() {
            if pid == root_pid {
                continue;
            }
            let pid_str = pid.to_string();
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let snapshot = sample_process_tree_memory(root_pid);
        if snapshot.pids.is_empty() {
            return;
        }

        // Signal children in reverse BFS order (leaves first, root last).
        for &pid in snapshot.pids.iter().rev() {
            let pid_s = pid.to_string();
            let _ = Command::new("kill")
                .args(["-TERM", &pid_s])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        let deadline = std::time::Instant::now() + Duration::from_millis(300);
        while std::time::Instant::now() < deadline {
            let remaining = sample_process_tree_memory(root_pid);
            if remaining.pids.is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let remaining = sample_process_tree_memory(root_pid);
        for &pid in remaining.pids.iter().rev() {
            let pid_s = pid.to_string();
            let _ = Command::new("kill")
                .args(["-KILL", &pid_s])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[cfg(target_os = "windows")]
fn run_windows_powershell(script: &str) -> Option<String> {
    let args = ["-NoProfile", "-NonInteractive", "-Command", script];
    run_command_trimmed("powershell", &args).or_else(|| run_command_trimmed("pwsh", &args))
}

#[cfg(target_os = "windows")]
fn sample_windows_self_rss_kb(pid: u32) -> Option<u64> {
    let script = format!("(Get-Process -Id {pid} -ErrorAction SilentlyContinue).WorkingSet64");
    let out = run_windows_powershell(&script)?;
    parse_windows_working_set_kb(&out)
}

#[cfg(target_os = "windows")]
fn sample_windows_cim_tree(root_pid: u32) -> Option<ProcessTreeMemory> {
    let output = run_windows_powershell(WINDOWS_PROCESS_TABLE_SCRIPT)?;
    let rows = parse_windows_process_table(&output);

    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut rss_by_pid: HashMap<u32, u64> = HashMap::new();
    let mut live_pids: HashSet<u32> = HashSet::new();

    for (pid, ppid, rss_kb) in rows {
        live_pids.insert(pid);
        rss_by_pid.insert(pid, rss_kb);
        children_map.entry(ppid).or_default().push(pid);
    }

    let pids = collect_descendant_pids(root_pid, &children_map, &live_pids);
    let tree_rss_kb = pids
        .iter()
        .filter_map(|pid| rss_by_pid.get(pid).copied())
        .fold(0u64, u64::saturating_add);

    Some(ProcessTreeMemory {
        root_pid,
        tree_rss_kb,
        tree_pss_kb: None,
        process_count: pids.len(),
        pids,
    })
}

#[cfg(target_os = "windows")]
fn sample_windows_cim_tree_cpu_secs(root_pid: u32) -> Option<f64> {
    let script = "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId) $($_.KernelModeTime) $($_.UserModeTime)\" }";
    let output = run_windows_powershell(script)?;
    let rows = parse_windows_process_cpu_table(&output);

    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut cpu_by_pid: HashMap<u32, f64> = HashMap::new();
    let mut live_pids: HashSet<u32> = HashSet::new();

    for (pid, ppid, cpu_secs) in rows {
        live_pids.insert(pid);
        cpu_by_pid.insert(pid, cpu_secs);
        children_map.entry(ppid).or_default().push(pid);
    }

    let pids = collect_descendant_pids(root_pid, &children_map, &live_pids);
    if pids.is_empty() {
        return None;
    }
    let total: f64 = pids
        .iter()
        .filter_map(|pid| cpu_by_pid.get(pid).copied())
        .sum();
    Some(total)
}

#[cfg(target_os = "windows")]
fn detect_windows_hardware() -> WindowsHardwareFields {
    let script = concat!(
        "$os = Get-CimInstance Win32_OperatingSystem; ",
        "$cs = Get-CimInstance Win32_ComputerSystem; ",
        "$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1; ",
        "$gpus = (Get-CimInstance Win32_VideoController | Where-Object { $_.Name } | ForEach-Object { $_.Name.Trim() }) -join ', '; ",
        "Write-Output \"OS=$($os.Caption)\"; ",
        "Write-Output \"KERNEL=Windows NT $($os.Version) (Build $($os.BuildNumber))\"; ",
        "Write-Output \"CPU=$($cpu.Name)\"; ",
        "Write-Output \"RAM_BYTES=$($cs.TotalPhysicalMemory)\"; ",
        "Write-Output \"GPU=$gpus\""
    );
    run_windows_powershell(script)
        .map(|out| parse_windows_hardware_kv(&out))
        .unwrap_or_default()
}

#[cfg(not(target_os = "windows"))]
fn collect_linux_proc_tree_pids(root_pid: u32) -> Option<Vec<u32>> {
    let entries = fs::read_dir("/proc").ok()?;
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut live_pids: HashSet<u32> = HashSet::new();

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let stat_path = entry.path().join("stat");
        let Ok(stat_text) = fs::read_to_string(&stat_path) else {
            continue;
        };
        if let Some((pid, ppid)) = parse_proc_stat_ppid(&stat_text) {
            live_pids.insert(pid);
            children_map.entry(ppid).or_default().push(pid);
        }
    }

    Some(collect_descendant_pids(root_pid, &children_map, &live_pids))
}

#[cfg(not(target_os = "windows"))]
fn sample_linux_proc_tree(root_pid: u32) -> Option<ProcessTreeMemory> {
    let pids = collect_linux_proc_tree_pids(root_pid)?;
    if pids.is_empty() {
        return Some(ProcessTreeMemory {
            root_pid,
            tree_rss_kb: 0,
            tree_pss_kb: None,
            process_count: 0,
            pids: Vec::new(),
        });
    }

    let mut total_rss_kb = 0u64;
    let mut total_pss_kb = 0u64;
    let mut any_pss = false;
    let mut alive_pids = Vec::with_capacity(pids.len());

    for pid in pids {
        let status_path = format!("/proc/{pid}/status");
        let Ok(status_text) = fs::read_to_string(&status_path) else {
            continue;
        };
        if let Some(rss) = parse_status_vm_rss_kb(&status_text) {
            total_rss_kb = total_rss_kb.saturating_add(rss);
            alive_pids.push(pid);
        }
        let smaps_path = format!("/proc/{pid}/smaps_rollup");
        if let Ok(smaps_text) = fs::read_to_string(&smaps_path)
            && let Some(pss) = parse_smaps_pss_kb(&smaps_text)
        {
            total_pss_kb = total_pss_kb.saturating_add(pss);
            any_pss = true;
        }
    }

    Some(ProcessTreeMemory {
        root_pid,
        tree_rss_kb: total_rss_kb,
        tree_pss_kb: any_pss.then_some(total_pss_kb),
        process_count: alive_pids.len(),
        pids: alive_pids,
    })
}

#[cfg(not(target_os = "windows"))]
fn sample_ps_fallback_tree(root_pid: u32) -> Option<ProcessTreeMemory> {
    let output = run_command_trimmed("ps", &PS_PROCESS_TABLE_ARGS)?;
    let rows = parse_ps_table(&output);
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut rss_by_pid: HashMap<u32, u64> = HashMap::new();
    let mut live_pids: HashSet<u32> = HashSet::new();

    for (pid, ppid, rss_kb) in rows {
        live_pids.insert(pid);
        rss_by_pid.insert(pid, rss_kb);
        children_map.entry(ppid).or_default().push(pid);
    }

    let pids = collect_descendant_pids(root_pid, &children_map, &live_pids);
    let tree_rss_kb = pids
        .iter()
        .filter_map(|pid| rss_by_pid.get(pid).copied())
        .fold(0u64, u64::saturating_add);

    Some(ProcessTreeMemory {
        root_pid,
        tree_rss_kb,
        tree_pss_kb: None,
        process_count: pids.len(),
        pids,
    })
}

#[cfg(not(target_os = "windows"))]
fn linux_clock_ticks_per_sec() -> f64 {
    static CLK_TCK: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *CLK_TCK.get_or_init(|| {
        run_command_trimmed("getconf", &["CLK_TCK"])
            .and_then(|raw| raw.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(100.0)
    })
}

#[cfg(not(target_os = "windows"))]
fn sample_linux_proc_tree_cpu_secs(root_pid: u32) -> Option<f64> {
    let pids = collect_linux_proc_tree_pids(root_pid)?;
    if pids.is_empty() {
        return None;
    }
    let mut total_ticks = 0u64;
    let mut sampled = 0usize;
    for pid in pids {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(stat_text) = fs::read_to_string(&stat_path) else {
            continue;
        };
        if let Some(ticks) = parse_proc_stat_cpu_ticks(&stat_text) {
            total_ticks = total_ticks.saturating_add(ticks);
            sampled += 1;
        }
    }
    (sampled > 0).then(|| (total_ticks as f64) / linux_clock_ticks_per_sec())
}

#[cfg(not(target_os = "windows"))]
fn sample_ps_fallback_tree_cpu_secs(root_pid: u32) -> Option<f64> {
    let output = run_command_trimmed("ps", &["-eo", "pid=,ppid=,time="])?;
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut cpu_by_pid: HashMap<u32, f64> = HashMap::new();
    let mut live_pids: HashSet<u32> = HashSet::new();

    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(ppid_s), Some(time_s)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(pid), Ok(ppid), Some(secs)) = (
            pid_s.parse::<u32>(),
            ppid_s.parse::<u32>(),
            parse_ps_cputime_secs(time_s),
        ) {
            live_pids.insert(pid);
            cpu_by_pid.insert(pid, secs);
            children_map.entry(ppid).or_default().push(pid);
        }
    }

    let pids = collect_descendant_pids(root_pid, &children_map, &live_pids);
    if pids.is_empty() {
        return None;
    }
    let total: f64 = pids
        .iter()
        .filter_map(|pid| cpu_by_pid.get(pid).copied())
        .sum();
    Some(total)
}

#[cfg(not(target_os = "windows"))]
fn detect_os_name() -> String {
    if let Ok(os_release) = fs::read_to_string("/etc/os-release") {
        for line in os_release.lines() {
            if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
                return val.trim_matches('"').to_owned();
            }
        }
    }
    if cfg!(target_os = "macos")
        && let Some(ver) = run_command_trimmed("sw_vers", &["-productVersion"])
    {
        return format!("macOS {ver}");
    }
    std::env::consts::OS.to_owned()
}

#[cfg(not(target_os = "windows"))]
fn detect_kernel_version() -> String {
    run_command_trimmed("uname", &["-sr"]).unwrap_or_else(|| std::env::consts::OS.to_owned())
}

#[cfg(not(target_os = "windows"))]
fn detect_cpu_model() -> String {
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            if let Some((key, val)) = line.split_once(':') {
                let k = key.trim();
                if k == "model name" || k == "Hardware" || k == "Processor" {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_owned();
                    }
                }
            }
        }
    }
    if cfg!(target_os = "macos")
        && let Some(brand) = run_command_trimmed("sysctl", &["-n", "machdep.cpu.brand_string"])
    {
        return brand;
    }
    format!("{} CPU", std::env::consts::ARCH)
}

#[cfg(not(target_os = "windows"))]
fn detect_total_ram_mb() -> u64 {
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:")
                && let Some(kb_str) = rest.split_whitespace().next()
                && let Ok(kb) = kb_str.parse::<u64>()
            {
                return kb / 1024;
            }
        }
    }
    if cfg!(target_os = "macos")
        && let Some(bytes_str) = run_command_trimmed("sysctl", &["-n", "hw.memsize"])
        && let Ok(bytes) = bytes_str.parse::<u64>()
    {
        return bytes / (1024 * 1024);
    }
    0
}

#[cfg(not(target_os = "windows"))]
fn detect_gpu_and_display() -> String {
    let mut parts = Vec::new();

    if let Ok(vk_icd) = std::env::var("VK_ICD_FILENAMES")
        && !vk_icd.is_empty()
    {
        if vk_icd.contains("lvp_icd") || vk_icd.contains("lavapipe") {
            parts.push(format!("Lavapipe Software Vulkan ({vk_icd})"));
        } else {
            parts.push(format!("VK_ICD={vk_icd}"));
        }
    } else if (Path::new("/usr/share/vulkan/icd.d/lvp_icd.json").exists()
        || Path::new("/usr/share/vulkan/icd.d/lvp_icd.x86_64.json").exists())
        && !Path::new("/dev/dri/renderD128").exists()
    {
        parts.push("Lavapipe Software Vulkan (no hardware /dev/dri)".to_owned());
    }

    if let Ok(wayland) = std::env::var("WAYLAND_DISPLAY")
        && !wayland.is_empty()
    {
        parts.push(format!("Wayland ({wayland})"));
    } else if let Ok(display) = std::env::var("DISPLAY")
        && !display.is_empty()
    {
        parts.push(format!("X11 ({display})"));
    } else if cfg!(target_os = "macos") {
        parts.push("Metal / Quartz Compositor".to_owned());
    } else {
        parts.push("Headless (no DISPLAY/WAYLAND_DISPLAY)".to_owned());
    }

    parts.join("; ")
}

fn run_command_trimmed(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_tree_pids_come_from_unix_and_windows_process_tables() {
        // Third column: KiB from `ps`, bytes (beyond `u32`) from CIM.
        let table =
            "  10     1  5120\r\n  12    11  9000000000\r\n  11    10  0\r\n  20     1  64\r\n";
        assert_eq!(parse_process_tree_pids(10, table), vec![10, 11, 12]);
        assert!(parse_process_tree_pids(99, table).is_empty());
    }

    #[test]
    fn parses_proc_stat_with_spaces_and_nested_parens_in_comm() {
        let simple = "1234 (shale) S 1000 1234 1234 0 -1 4194304 120 0 0 0 10 2";
        assert_eq!(parse_proc_stat_ppid(simple), Some((1234, 1000)));

        let electron_helper =
            "9876 (Cherry Studio Helper (Renderer)) R 4321 4321 4321 0 -1 4194304 500 0 0 0";
        assert_eq!(parse_proc_stat_ppid(electron_helper), Some((9876, 4321)));
    }

    #[test]
    fn parses_vm_rss_and_smaps_pss() {
        let status = "Name:\tshale\nState:\tS (sleeping)\nVmSize:\t  512000 kB\nVmRSS:\t   34816 kB\nThreads:\t8\n";
        assert_eq!(parse_status_vm_rss_kb(status), Some(34_816));

        let smaps = "00400000-7fff0000 ---p 00000000 00:00 0 [rollup]\nRss:               34816 kB\nPss:               21940 kB\nShared_Clean:      14000 kB\n";
        assert_eq!(parse_smaps_pss_kb(smaps), Some(21_940));
    }

    #[test]
    fn collects_full_descendant_tree_without_cycles() {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        children.insert(100, vec![101, 102]);
        children.insert(101, vec![103]);
        children.insert(102, vec![104, 105]);
        children.insert(999, vec![1000]);
        let live: HashSet<u32> = [100, 101, 102, 103, 104, 105, 999, 1000]
            .into_iter()
            .collect();

        let tree = collect_descendant_pids(100, &children, &live);
        assert_eq!(tree, vec![100, 101, 102, 103, 104, 105]);
    }

    #[test]
    fn parses_windows_cim_process_table_and_working_set() {
        assert_eq!(
            parse_windows_working_set_kb("  35651584 \r\n"),
            Some(34_816)
        );
        assert_eq!(parse_windows_working_set_kb("0"), None);

        let cim = "\
400 100 16777216\r\n\
401 400 8388608\r\n\
402 400 4194304\r\n\
999 1 1048576\r\n";
        let rows = parse_windows_process_table(cim);
        assert_eq!(
            rows,
            vec![
                (400, 100, 16_384),
                (401, 400, 8_192),
                (402, 400, 4_096),
                (999, 1, 1_024),
            ]
        );
    }

    #[test]
    fn parses_windows_hardware_kv_disclosure() {
        let output = "\
OS=Microsoft Windows Server 2022 Datacenter\r\n\
KERNEL=Windows NT 10.0.20348 (Build 20348)\r\n\
CPU=AMD EPYC 7763 64-Core Processor\r\n\
RAM_BYTES=17179869184\r\n\
GPU=Microsoft Hyper-V Video\r\n";
        let hw = parse_windows_hardware_kv(output);
        assert_eq!(
            hw.os.as_deref(),
            Some("Microsoft Windows Server 2022 Datacenter")
        );
        assert_eq!(
            hw.kernel.as_deref(),
            Some("Windows NT 10.0.20348 (Build 20348)")
        );
        assert_eq!(
            hw.cpu_model.as_deref(),
            Some("AMD EPYC 7763 64-Core Processor")
        );
        assert_eq!(hw.total_ram_mib, 16_384);
        assert_eq!(
            hw.gpu_and_display.as_deref(),
            Some("Microsoft Hyper-V Video (DirectX / DWM)")
        );
    }

    #[test]
    fn parses_proc_stat_cpu_ticks_and_ps_cputime() {
        // After `(comm)`: state(0) ppid(1) pgrp(2) session(3) tty(4) tpgid(5) flags(6)
        // minflt(7) cminflt(8) majflt(9) cmajflt(10) utime(11)=42 stime(12)=8
        let stat = "1234 (shale (main)) S 1000 1234 1234 0 -1 4194304 120 0 0 0 42 8 0 0 20 0";
        assert_eq!(parse_proc_stat_cpu_ticks(stat), Some(50));

        assert_eq!(parse_ps_cputime_secs("00:01.25"), Some(1.25));
        assert_eq!(parse_ps_cputime_secs("01:02:03"), Some(3_723.0));
        assert_eq!(parse_ps_cputime_secs("2-01:00:05"), Some(176_405.0));
        assert_eq!(parse_ps_cputime_secs(""), None);
    }

    #[test]
    fn parses_windows_process_cpu_table_and_software_rasterizer_detection() {
        let cim = "400 100 15000000 5000000\r\n401 400 2500000 2500000\r\n";
        let rows = parse_windows_process_cpu_table(cim);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 400);
        assert!((rows[0].2 - 2.0).abs() < 1e-6);
        assert!((rows[1].2 - 0.5).abs() < 1e-6);

        assert!(is_software_rasterizer_env(
            "Lavapipe Software Vulkan (no hardware /dev/dri); X11 (:99)"
        ));
    }

    #[test]
    fn samples_current_process_rss_bytes_and_validates_abi_layouts() {
        assert_eq!(std::mem::size_of::<MachTaskBasicInfo>(), 48);
        assert_eq!(
            std::mem::size_of::<WinProcessMemoryCounters>(),
            8 + 8 * std::mem::size_of::<usize>()
        );
        assert_eq!(
            parse_proc_statm_rss_bytes("12000 9728 4000 100 0 8000 0", 4096),
            Some(9728 * 4096)
        );
        assert_eq!(parse_proc_statm_rss_bytes("12000 0", 4096), None);
        assert_eq!(parse_proc_statm_rss_bytes("12000 100", 0), None);

        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            let rss = current_process_rss_bytes();
            assert!(
                rss.is_some_and(|b| b > 1024 * 1024),
                "expected current_process_rss_bytes > 1 MiB, got {rss:?}"
            );
        }
    }
}
