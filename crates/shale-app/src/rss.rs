//! Lightweight process resident memory (RSS) sampler for the titlebar perf chip.
//!
//! Uses native OS interfaces on every target without spawning subprocesses:
//! - Linux: `/proc/self/status` (`VmRSS`) with `/proc/self/statm` fallback using the real OS page size.
//! - macOS: Mach `task_info(MACH_TASK_BASIC_INFO)` directly in-process (zero `/bin/ps` forks).
//! - Windows: `K32GetProcessMemoryInfo` via `kernel32.dll`.
//!
//! Always intended to run off the GPUI UI thread and publish into an atomic.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Minimum MiB delta required to publish a background RSS update and repaint the UI.
pub const RSS_CHANGE_THRESHOLD_MIB: f32 = 0.1;

/// Maximum polling interval reached via exponential backoff while RSS remains steady
/// on an active, visible window displaying the perf chip.
pub const MAX_ADAPTIVE_RSS_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Converts a raw byte count into MiB (`0.0` when `bytes == 0`).
#[must_use]
pub fn rss_bytes_to_mib(bytes: u64) -> f32 {
    if bytes == 0 {
        return 0.0;
    }
    (bytes as f64 / (1024.0 * 1024.0)) as f32
}

/// Returns `true` when `next_mib` is positive, finite, and differs from `prev_mib`
/// by at least [`RSS_CHANGE_THRESHOLD_MIB`].
#[must_use]
pub fn rss_mib_changed(prev_mib: f32, next_mib: f32) -> bool {
    next_mib.is_finite()
        && next_mib > 0.0
        && (prev_mib - next_mib).abs() >= RSS_CHANGE_THRESHOLD_MIB
}

/// Computes the next adaptive polling interval: resets to `base` whenever RSS changed
/// meaningfully, or backs off exponentially up to `max` when RSS is steady.
#[must_use]
pub fn next_adaptive_rss_interval(
    current: Duration,
    base: Duration,
    max: Duration,
    changed: bool,
) -> Duration {
    let base = base.max(Duration::from_millis(1));
    let max = max.max(base);
    if changed {
        base
    } else {
        current.max(base).saturating_mul(2).min(max)
    }
}

/// Timing configuration for [`run_adaptive_rss_sampler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveRssConfig {
    /// Active polling interval used immediately after activation or an RSS change.
    pub base_interval: Duration,
    /// Upper bound for exponential backoff while RSS remains steady.
    pub max_interval: Duration,
}

impl AdaptiveRssConfig {
    /// Creates an adaptive RSS polling schedule anchored at `base_interval`.
    #[must_use]
    pub fn new(base_interval: Duration) -> Self {
        let base = base_interval.max(Duration::from_millis(1));
        Self {
            base_interval: base,
            max_interval: base.max(MAX_ADAPTIVE_RSS_POLL_INTERVAL),
        }
    }
}

/// Monotonically sequenced RSS reading published from the engine sampler to the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RssSnapshot {
    /// Resident set size in bytes (`0` if unavailable).
    pub bytes: u64,
    /// Monotonic publication sequence number.
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RssControlState {
    active: bool,
    refresh_gen: u64,
}

/// Thread-safe handle used by the UI coordinator to pause, resume, or trigger an
/// immediate on-demand RSS sample in [`run_adaptive_rss_sampler`].
#[derive(Debug, Clone)]
pub struct RssTelemetryControl {
    tx: watch::Sender<RssControlState>,
}

impl RssTelemetryControl {
    /// Marks live RSS telemetry as active and requests an immediate off-thread sample.
    pub fn activate_and_refresh(&self) {
        self.tx.send_modify(|state| {
            state.active = true;
            state.refresh_gen = state.refresh_gen.wrapping_add(1);
        });
    }

    /// Enables (with immediate refresh) or pauses background RSS sampling.
    ///
    /// Pausing when already paused is a no-op and does not wake the sampler task.
    pub fn set_active(&self, active: bool) {
        if active {
            self.activate_and_refresh();
        } else {
            self.tx.send_if_modified(|state| {
                if !state.active {
                    return false;
                }
                state.active = false;
                true
            });
        }
    }

    /// Returns whether live RSS polling is currently active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.tx.borrow().active
    }

    /// Returns the monotonic on-demand refresh generation counter.
    #[must_use]
    pub fn refresh_gen(&self) -> u64 {
        self.tx.borrow().refresh_gen
    }
}

/// Receiver side of [`RssTelemetryControl`] consumed by [`run_adaptive_rss_sampler`].
#[derive(Debug)]
pub struct RssControlReceiver {
    rx: watch::Receiver<RssControlState>,
}

/// Creates a paused-by-default control channel and snapshot broadcast sender for
/// adaptive RSS telemetry.
#[must_use]
pub fn rss_telemetry_channel(
    initial_bytes: u64,
) -> (
    RssTelemetryControl,
    RssControlReceiver,
    watch::Sender<RssSnapshot>,
) {
    let (control_tx, control_rx) = watch::channel(RssControlState::default());
    let (update_tx, _update_rx) = watch::channel(RssSnapshot {
        bytes: initial_bytes,
        seq: 0,
    });
    (
        RssTelemetryControl { tx: control_tx },
        RssControlReceiver { rx: control_rx },
        update_tx,
    )
}

/// Coordinates live-RSS demand across any number of open GPUI windows so the
/// engine sampler only runs while at least one focused, visible window displays
/// the live performance chip.
#[derive(Debug)]
pub struct RssDemandTracker {
    next_slot: u64,
    slots: HashMap<u64, bool>,
    control: RssTelemetryControl,
}

impl RssDemandTracker {
    /// Creates a new tracker wired to `control` (starts with zero active demand).
    #[must_use]
    pub fn new(control: RssTelemetryControl) -> Self {
        Self {
            next_slot: 1,
            slots: HashMap::new(),
            control,
        }
    }

    /// Reserves a unique window slot initialized as not displaying live RSS.
    pub fn allocate_slot(&mut self) -> u64 {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.wrapping_add(1).max(1);
        self.slots.insert(slot, false);
        slot
    }

    /// Updates whether `slot` currently has a focused, visible live-RSS indicator.
    ///
    /// Transitioning `false -> true` activates polling and triggers an immediate
    /// on-demand refresh; when the last visible slot becomes `false`, polling
    /// pauses completely.
    pub fn set_slot_visible(&mut self, slot: u64, visible: bool) {
        let prev = self.slots.insert(slot, visible).unwrap_or(false);
        if visible {
            if !prev {
                self.control.activate_and_refresh();
            }
        } else if self.visible_count() == 0 {
            self.control.set_active(false);
        }
    }

    /// Removes a closed window slot and pauses polling if no visible slots remain.
    pub fn remove_slot(&mut self, slot: u64) {
        self.slots.remove(&slot);
        if self.visible_count() == 0 {
            self.control.set_active(false);
        }
    }

    /// Requests an immediate RSS refresh if at least one slot is currently visible.
    pub fn trigger_refresh_if_active(&self) {
        if self.visible_count() > 0 {
            self.control.activate_and_refresh();
        }
    }

    /// Returns the number of currently visible live-RSS window slots.
    #[must_use]
    pub fn visible_count(&self) -> usize {
        self.slots.values().filter(|&&visible| visible).count()
    }

    /// Returns whether `slot` is currently marked visible.
    #[must_use]
    pub fn is_slot_visible(&self, slot: u64) -> bool {
        self.slots.get(&slot).copied().unwrap_or(false)
    }

    /// Returns a reference to the underlying [`RssTelemetryControl`].
    #[must_use]
    pub fn control(&self) -> &RssTelemetryControl {
        &self.control
    }
}

/// Adaptive off-thread RSS sampler loop.
///
/// - When inactive (default, unfocused, minimized, or perf chip hidden): parks on
///   `control_rx.changed()` with **zero** armed timers and **zero** periodic wakeups.
/// - On activation or explicit refresh: samples immediately and publishes a fresh
///   [`RssSnapshot`] to wake the single UI fan-out coordinator.
/// - While active: polls at `config.base_interval` when RSS changes by at least
///   [`RSS_CHANGE_THRESHOLD_MIB`], and exponentially backs off up to `config.max_interval`
///   without waking the UI when RSS is steady.
pub async fn run_adaptive_rss_sampler<F>(
    config: AdaptiveRssConfig,
    rss_bytes: Arc<AtomicU64>,
    mut control_rx: RssControlReceiver,
    update_tx: watch::Sender<RssSnapshot>,
    shutdown: CancellationToken,
    mut sample_fn: F,
) where
    F: FnMut() -> Option<u64>,
{
    let base_interval = config.base_interval.max(Duration::from_millis(1));
    let max_interval = config.max_interval.max(base_interval);

    let mut last_published_mib = rss_bytes_to_mib(rss_bytes.load(Ordering::Relaxed));
    // Start with `None` rather than sampling `control_rx.rx.borrow().refresh_gen` so an
    // `activate_and_refresh()` call that wins the race before this task is first polled
    // still triggers a forced snapshot even if RSS matches `last_published_mib`.
    let mut last_refresh_gen: Option<u64> = None;
    let mut snapshot_seq: u64 = 0;

    loop {
        let state = *control_rx.rx.borrow_and_update();
        if !state.active {
            // Completely paused: zero armed Tokio timers and zero periodic wakeups.
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                changed = control_rx.rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    continue;
                }
            }
        }

        // Active: perform an immediate sample on transition or explicit refresh.
        let force_publish = last_refresh_gen != Some(state.refresh_gen);
        last_refresh_gen = Some(state.refresh_gen);
        let mut current_interval = base_interval;

        if let Some(bytes) = sample_fn() {
            rss_bytes.store(bytes, Ordering::Relaxed);
            let next_mib = rss_bytes_to_mib(bytes);
            if force_publish || rss_mib_changed(last_published_mib, next_mib) {
                last_published_mib = next_mib;
                snapshot_seq = snapshot_seq.wrapping_add(1);
                let _ = update_tx.send(RssSnapshot {
                    bytes,
                    seq: snapshot_seq,
                });
            }
        }

        // Active adaptive loop: backs off when steady and exits immediately on pause/refresh/shutdown.
        loop {
            let sleep = tokio::time::sleep(current_interval);
            tokio::pin!(sleep);

            tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                changed = control_rx.rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break;
                }
                () = &mut sleep => {
                    if let Some(bytes) = sample_fn() {
                        rss_bytes.store(bytes, Ordering::Relaxed);
                        let next_mib = rss_bytes_to_mib(bytes);
                        let changed = rss_mib_changed(last_published_mib, next_mib);
                        current_interval = next_adaptive_rss_interval(
                            current_interval,
                            base_interval,
                            max_interval,
                            changed,
                        );
                        if changed {
                            last_published_mib = next_mib;
                            snapshot_seq = snapshot_seq.wrapping_add(1);
                            let _ = update_tx.send(RssSnapshot {
                                bytes,
                                seq: snapshot_seq,
                            });
                        }
                    } else {
                        current_interval = next_adaptive_rss_interval(
                            current_interval,
                            base_interval,
                            max_interval,
                            false,
                        );
                    }
                }
            }
        }
    }
}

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
#[allow(dead_code)]
struct ProcessMemoryCounters {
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
    // ABI layout, and `cb` matches its byte length.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, cb) };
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
        assert_eq!(
            std::mem::size_of::<ProcessMemoryCounters>(),
            8 + 8 * std::mem::size_of::<usize>()
        );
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

    #[test]
    fn adaptive_rss_backoff_doubles_when_steady_and_resets_on_change() {
        let base = Duration::from_secs(2);
        let max = Duration::from_secs(15);

        let d1 = next_adaptive_rss_interval(base, base, max, false);
        assert_eq!(d1, Duration::from_secs(4));
        let d2 = next_adaptive_rss_interval(d1, base, max, false);
        assert_eq!(d2, Duration::from_secs(8));
        let d3 = next_adaptive_rss_interval(d2, base, max, false);
        assert_eq!(d3, Duration::from_secs(15));
        let d4 = next_adaptive_rss_interval(d3, base, max, false);
        assert_eq!(d4, Duration::from_secs(15));

        // Any meaningful RSS change immediately resets to base interval.
        let reset = next_adaptive_rss_interval(d4, base, max, true);
        assert_eq!(reset, base);
    }

    #[test]
    fn rss_demand_tracker_coordinates_multi_window_activation_and_pauses_when_empty() {
        let (control, _rx, _tx) = rss_telemetry_channel(0);
        let mut tracker = RssDemandTracker::new(control.clone());
        assert!(!control.is_active());
        assert_eq!(control.refresh_gen(), 0);

        let w1 = tracker.allocate_slot();
        let w2 = tracker.allocate_slot();
        assert!(!control.is_active());
        assert_eq!(tracker.visible_count(), 0);

        // First window shows live RSS -> activates & requests immediate refresh.
        tracker.set_slot_visible(w1, true);
        assert!(control.is_active());
        assert_eq!(control.refresh_gen(), 1);
        assert_eq!(tracker.visible_count(), 1);

        // Redundant true on same window does not spuriously bump refresh_gen.
        tracker.set_slot_visible(w1, true);
        assert_eq!(control.refresh_gen(), 1);

        // Second window becomes visible -> stays active & triggers refresh for newly visible window.
        tracker.set_slot_visible(w2, true);
        assert!(control.is_active());
        assert_eq!(control.refresh_gen(), 2);
        assert_eq!(tracker.visible_count(), 2);

        // First window loses focus -> remains active while second window is still visible.
        tracker.set_slot_visible(w1, false);
        assert!(control.is_active());
        assert_eq!(tracker.visible_count(), 1);

        // Second window hides -> zero visible windows -> pauses completely.
        tracker.set_slot_visible(w2, false);
        assert!(!control.is_active());
        assert_eq!(tracker.visible_count(), 0);

        // Re-activate w1 and close it directly -> pauses completely.
        tracker.set_slot_visible(w1, true);
        assert!(control.is_active());
        tracker.remove_slot(w1);
        assert!(!control.is_active());
        assert_eq!(tracker.visible_count(), 0);
    }

    #[tokio::test]
    async fn adaptive_rss_sampler_has_zero_wakeups_when_paused() {
        use std::sync::atomic::AtomicUsize;

        let rss_bytes = Arc::new(AtomicU64::new(40 * 1024 * 1024));
        let (control, control_rx, update_tx) = rss_telemetry_channel(40 * 1024 * 1024);
        let update_rx = update_tx.subscribe();
        let shutdown = CancellationToken::new();
        let sample_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&sample_count);

        let task = tokio::spawn(run_adaptive_rss_sampler(
            AdaptiveRssConfig {
                base_interval: Duration::from_millis(10),
                max_interval: Duration::from_millis(80),
            },
            Arc::clone(&rss_bytes),
            control_rx,
            update_tx,
            shutdown.clone(),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Some(55 * 1024 * 1024)
            },
        ));

        // Leave paused across >10 base intervals: must perform zero samples and emit zero updates.
        assert!(!control.is_active());
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            sample_count.load(Ordering::SeqCst),
            0,
            "paused RSS sampler must perform zero background wakeups"
        );
        assert!(
            !update_rx.has_changed().unwrap(),
            "paused RSS sampler must emit zero UI notifications"
        );

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn adaptive_rss_sampler_updates_when_active_skips_steady_ui_notifies_and_pauses_cleanly()
    {
        use std::sync::atomic::AtomicUsize;

        let simulated_rss = Arc::new(AtomicU64::new(50 * 1024 * 1024));
        let rss_bytes = Arc::new(AtomicU64::new(40 * 1024 * 1024));
        let (control, control_rx, update_tx) = rss_telemetry_channel(40 * 1024 * 1024);
        let mut update_rx = update_tx.subscribe();
        let shutdown = CancellationToken::new();
        let sample_count = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&sample_count);
        let sim = Arc::clone(&simulated_rss);
        let task = tokio::spawn(run_adaptive_rss_sampler(
            AdaptiveRssConfig {
                base_interval: Duration::from_millis(15),
                max_interval: Duration::from_millis(120),
            },
            Arc::clone(&rss_bytes),
            control_rx,
            update_tx,
            shutdown.clone(),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Some(sim.load(Ordering::SeqCst))
            },
        ));

        // 1. Activate -> immediate sample & UI update.
        control.activate_and_refresh();
        tokio::time::timeout(Duration::from_secs(1), update_rx.changed())
            .await
            .expect("activation must publish immediately")
            .unwrap();
        let snap1 = *update_rx.borrow_and_update();
        assert_eq!(snap1.bytes, 50 * 1024 * 1024);
        assert_eq!(rss_bytes.load(Ordering::Relaxed), 50 * 1024 * 1024);

        // 2. While RSS stays steady (within 0.1 MiB), background ticks must NOT emit redundant UI notifications.
        simulated_rss.store(50 * 1024 * 1024 + 10_000, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert!(
            !update_rx.has_changed().unwrap(),
            "steady RSS must not wake the GPUI coordinator"
        );

        // 3. When RSS increases meaningfully (+4 MiB), the sampler publishes the updated reading.
        simulated_rss.store(54 * 1024 * 1024, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(1), update_rx.changed())
            .await
            .expect("meaningful RSS change must publish to UI")
            .unwrap();
        let snap2 = *update_rx.borrow_and_update();
        assert_eq!(snap2.bytes, 54 * 1024 * 1024);
        assert!(snap2.seq > snap1.seq);

        // 4. Pause -> wait briefly for any in-flight tick to settle, then confirm zero further wakeups.
        control.set_active(false);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let count_after_pause = sample_count.load(Ordering::SeqCst);
        let _ = update_rx.borrow_and_update();
        simulated_rss.store(72 * 1024 * 1024, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            sample_count.load(Ordering::SeqCst),
            count_after_pause,
            "deactivated RSS sampler must perform zero additional samples"
        );
        assert!(
            !update_rx.has_changed().unwrap(),
            "deactivated RSS sampler must emit zero UI notifications"
        );

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn adaptive_rss_sampler_publishes_first_refresh_when_pre_activated_with_steady_sample() {
        let initial_bytes = 40 * 1024 * 1024;
        let rss_bytes = Arc::new(AtomicU64::new(initial_bytes));
        let (control, control_rx, update_tx) = rss_telemetry_channel(initial_bytes);

        // Activate before the sampler task is spawned/first polled, then subscribe.
        control.activate_and_refresh();
        let mut update_rx = update_tx.subscribe();
        assert_eq!(update_rx.borrow().seq, 0);

        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run_adaptive_rss_sampler(
            AdaptiveRssConfig {
                base_interval: Duration::from_millis(15),
                max_interval: Duration::from_millis(120),
            },
            Arc::clone(&rss_bytes),
            control_rx,
            update_tx,
            shutdown.clone(),
            // Return the exact initial RSS on every sample so only a forced refresh can publish.
            move || Some(initial_bytes),
        ));

        tokio::time::timeout(Duration::from_secs(1), update_rx.changed())
            .await
            .expect("pre-activated sampler must publish the requested initial snapshot")
            .unwrap();
        let snap = *update_rx.borrow_and_update();
        assert_eq!(snap.bytes, initial_bytes);
        assert!(
            snap.seq > 0,
            "expected a new snapshot sequence number, got {}",
            snap.seq
        );

        // Subsequent steady ticks must not emit redundant UI notifications.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !update_rx.has_changed().unwrap(),
            "steady RSS after initial forced refresh must not emit redundant notifications"
        );

        shutdown.cancel();
        task.await.unwrap();
    }
}
