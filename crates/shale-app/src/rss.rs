//! Lightweight process resident memory (RSS) sampler for the titlebar perf chip.
//!
//! Uses native OS interfaces on every target without spawning subprocesses:
//! - Linux: `/proc/self/status` (`VmRSS`) with `/proc/self/statm` fallback using the real OS page size.
//! - macOS: Mach `task_info(MACH_TASK_BASIC_INFO)` directly in-process (zero `/bin/ps` forks).
//! - Windows: `K32GetProcessMemoryInfo` via `kernel32.dll`.
//!
//! Always intended to run off the GPUI UI thread and publish into an atomic.

/// Samples the current process's resident set size (RSS) in bytes.
#[must_use]
pub fn sample_process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        sample_linux_rss_bytes()
    }
    #[cfg(target_os = "macos")]
    {
        sample_macos_rss_bytes()
    }
    #[cfg(target_os = "windows")]
    {
        sample_windows_rss_bytes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Samples the current process's resident set size in MiB.
#[must_use]
pub fn sample_process_rss_mb() -> Option<f64> {
    sample_process_rss_bytes().map(|bytes| bytes as f64 / (1024.0 * 1024.0))
}

/// Formats an RSS byte reading for display (e.g. `"38 MB"`).
#[must_use]
pub fn format_rss_mb(bytes: u64) -> String {
    if bytes == 0 {
        return "-- MB".to_owned();
    }
    let mb = (bytes as f64 / (1024.0 * 1024.0)).round() as u64;
    format!("{mb} MB")
}

/// Queries the host OS memory page size in bytes (cached after the first call).
///
/// Correctly reports 16 KiB pages on ARM64 / Apple Silicon Linux systems rather
/// than assuming a hardcoded 4096-byte page size.
#[must_use]
pub fn query_os_page_size() -> u64 {
    #[cfg(unix)]
    {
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
    #[cfg(not(unix))]
    {
        4096
    }
}

#[cfg(target_os = "linux")]
fn sample_linux_rss_bytes() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(bytes) = parse_proc_status_vm_rss(&status)
    {
        return Some(bytes);
    }
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_proc_statm_rss(&statm, query_os_page_size())
}

/// Parses `VmRSS` from Linux `/proc/<pid>/status` contents into bytes.
#[must_use]
pub fn parse_proc_status_vm_rss(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("VmRSS:") {
            let mut parts = rest.split_whitespace();
            let raw = parts.next()?.parse::<u64>().ok()?;
            if raw == 0 {
                return None;
            }
            let multiplier: u64 = match parts.next() {
                None | Some("kB" | "KB" | "KiB" | "kb") => 1024,
                Some("B" | "b") => 1,
                Some("mB" | "MB" | "MiB" | "mb") => 1024 * 1024,
                Some("gB" | "GB" | "GiB" | "gb") => 1024 * 1024 * 1024,
                Some(_) => return None,
            };
            return Some(raw.saturating_mul(multiplier));
        }
    }
    None
}

/// Parses the resident page count from Linux `/proc/<pid>/statm` contents using
/// the caller-supplied OS `page_size` in bytes.
#[must_use]
pub fn parse_proc_statm_rss(contents: &str, page_size: u64) -> Option<u64> {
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

/// Exact Darwin XNU `<mach/task_info.h>` `mach_task_basic_info` layout (48 bytes).
#[cfg(any(target_os = "macos", test))]
#[repr(C)]
#[derive(Default)]
struct MachTaskBasicInfo {
    _virtual_size: u64,
    resident_size: u64,
    _resident_size_max: u64,
    _user_time: [i32; 2],
    _system_time: [i32; 2],
    _policy: i32,
    _suspend_count: i32,
}

#[cfg(target_os = "macos")]
fn sample_macos_rss_bytes() -> Option<u64> {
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
    // specifies its exact `natural_t` (u32) word length. `mach_task_self_`
    // identifies the current task port.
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

/// Exact Win32 `PROCESS_MEMORY_COUNTERS` layout from `<psapi.h>`.
#[cfg(any(target_os = "windows", test))]
#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    _page_fault_count: u32,
    _peak_working_set_size: usize,
    working_set_size: usize,
    _quota_peak_paged_pool_usage: usize,
    _quota_paged_pool_usage: usize,
    _quota_peak_non_paged_pool_usage: usize,
    _quota_non_paged_pool_usage: usize,
    _pagefile_usage: usize,
    _peak_pagefile_usage: usize,
}

#[cfg(target_os = "windows")]
fn sample_windows_rss_bytes() -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            ppsmemcounters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let cb = u32::try_from(std::mem::size_of::<ProcessMemoryCounters>()).ok()?;
    let mut counters = ProcessMemoryCounters {
        cb,
        ..ProcessMemoryCounters::default()
    };

    // SAFETY: `GetCurrentProcess` returns the valid pseudo-handle for the
    // current process, `counters` has the exact Win32 `PROCESS_MEMORY_COUNTERS`
    // ABI layout, and `counters.cb` matches its byte length.
    let ok =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, counters.cb) };
    if ok != 0 && counters.working_set_size > 0 {
        Some(counters.working_set_size as u64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_formats() {
        let status = "Name:\tshale\nVmSize:\t  500000 kB\nVmRSS:\t   38912 kB\n";
        assert_eq!(parse_proc_status_vm_rss(status), Some(38_912 * 1024));
        assert_eq!(
            parse_proc_status_vm_rss("VmRSS:\t   64 MB\n"),
            Some(64 * 1024 * 1024)
        );
        assert_eq!(parse_proc_status_vm_rss("VmRSS:\t   0 kB\n"), None);
        assert_eq!(parse_proc_status_vm_rss("VmRSS:\t   120 bogus\n"), None);

        assert_eq!(
            parse_proc_statm_rss("12000 9728 4000 100 0 8000 0", 4096),
            Some(9728 * 4096)
        );
        assert_eq!(
            parse_proc_statm_rss("12000 2432 1000 25 0 2000 0", 16_384),
            Some(2432 * 16_384)
        );
        assert_eq!(parse_proc_statm_rss("12000 9728", 0), None);
        assert_eq!(parse_proc_statm_rss("12000 0", 4096), None);

        assert_eq!(format_rss_mb(38 * 1024 * 1024), "38 MB");
        assert_eq!(format_rss_mb(0), "-- MB");
    }

    #[test]
    fn abi_layouts_match_platform_headers() {
        assert_eq!(std::mem::size_of::<MachTaskBasicInfo>(), 48);
        assert_eq!(std::mem::offset_of!(MachTaskBasicInfo, resident_size), 8);
        assert_eq!(MachTaskBasicInfo::default().resident_size, 0);

        assert_eq!(
            std::mem::size_of::<ProcessMemoryCounters>(),
            8 + 8 * std::mem::size_of::<usize>()
        );
        assert_eq!(std::mem::offset_of!(ProcessMemoryCounters, cb), 0);
        assert_eq!(
            std::mem::offset_of!(ProcessMemoryCounters, working_set_size),
            8 + std::mem::size_of::<usize>()
        );
        let counters = ProcessMemoryCounters::default();
        assert_eq!(counters.cb, 0);
        assert_eq!(counters.working_set_size, 0);

        let page = query_os_page_size();
        assert!(page >= 4096 && page.is_power_of_two());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_live_process_rss_on_linux() {
        let bytes = sample_process_rss_bytes();
        assert!(
            bytes.is_some_and(|b| b > 1024 * 1024),
            "expected > 1 MiB RSS, got {bytes:?}"
        );
    }
}
