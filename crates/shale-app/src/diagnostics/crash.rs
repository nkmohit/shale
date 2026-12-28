//! Panic hook writing crash reports and announcing recovered panics.
//!
//! Release builds unwind, so a panic in an engine task ends that task only. The
//! hook runs first on every panic, including ones that later abort because they
//! would cross an `extern "C"` frame such as a macOS UI callback.

use std::backtrace::Backtrace;
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use tokio::sync::broadcast;

use super::log_file::RotatingLog;
#[cfg(not(windows))]
use super::private_file_options;
use super::redact::describe_panic_payload;

/// Crash reports kept on disk; the oldest are deleted first.
const MAX_CRASH_REPORTS: usize = 10;

/// Reports written per process, so that a task panicking in a loop cannot evict
/// the report that explains the first failure or fill the disk.
const MAX_REPORTS_PER_PROCESS: usize = 5;

/// Pending notices retained for a slow subscriber.
const PANIC_NOTICE_CAPACITY: usize = 16;

static PANIC_NOTICES: LazyLock<broadcast::Sender<PanicNotice>> =
    LazyLock::new(|| broadcast::channel(PANIC_NOTICE_CAPACITY).0);

/// Announces that some thread or task of this process panicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicNotice {
    /// Crash report path, or `None` when no report could be written.
    pub crash_report: Option<PathBuf>,
}

/// Receives a [`PanicNotice`] for every later panic seen by the panic hook.
#[must_use]
pub fn subscribe_panic_notices() -> broadcast::Receiver<PanicNotice> {
    PANIC_NOTICES.subscribe()
}

/// Installs the process-wide panic hook on top of the current one.
///
/// Crash reports go next to `log`. Without a log directory the hook still
/// announces the panic. A panic that the code around it expects and handles only
/// gets a line in the log.
pub fn install_panic_hook(log: Option<Arc<RotatingLog>>) {
    let previous_hook = std::panic::take_hook();
    let reports_written = AtomicUsize::new(0);
    std::panic::set_hook(Box::new(move |info| {
        if shale_core::is_panic_expected() {
            if let Some(log) = log.as_deref() {
                log.try_write_line("WARN", "shale::panic", &panic_summary(info));
            }
            return;
        }
        previous_hook(info);

        let crash_report = log.as_deref().and_then(|log| {
            let sequence = reports_written.fetch_add(1, Ordering::Relaxed);
            let summary = panic_summary(info);
            let report = (sequence < MAX_REPORTS_PER_PROCESS)
                .then(|| write_crash_report(log.directory(), sequence, &summary).ok())
                .flatten();
            log.try_write_line("ERROR", "shale::panic", &summary);
            report
        });
        // Fails only when nobody is subscribed, for example during startup.
        let _ = PANIC_NOTICES.send(PanicNotice { crash_report });
    }));
}

fn panic_summary(info: &PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let location = info
        .location()
        .map_or_else(|| "unknown location".to_owned(), ToString::to_string);
    format!(
        "thread '{}' panicked at {location}: {}",
        thread.name().unwrap_or("unnamed"),
        describe_panic_payload(info.payload())
    )
}

fn write_crash_report(
    directory: &Path,
    sequence: usize,
    summary: &str,
) -> std::io::Result<PathBuf> {
    let _reentrancy_guard = super::log_file::suppress_reentrant_file_log();
    let now = chrono::Utc::now();
    let path = directory.join(format!(
        "crash-{}-{}-{sequence}.log",
        now.format("%Y%m%dT%H%M%SZ"),
        std::process::id()
    ));
    #[cfg(windows)]
    let mut file = shale_store::windows_acl::create_new_private_file(&path, false)?;
    #[cfg(not(windows))]
    let mut file = private_file_options()
        .write(true)
        .create_new(true)
        .open(&path)?;
    // Write the summary before capturing the backtrace: capturing allocates and
    // reads debug info, and the summary must survive if that fails.
    writeln!(
        file,
        "Shale {} on {} {}\nTime: {}\n{summary}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        now.to_rfc3339()
    )?;
    // Release binaries are stripped, so frames may have no names. The alternate
    // format prints their addresses, and the address of a known function lets a
    // maintainer undo address randomization with an unstripped build.
    writeln!(
        file,
        "Address of install_panic_hook: {:p}\nBacktrace:\n{:#}",
        install_panic_hook as *const (),
        Backtrace::force_capture()
    )?;
    prune_crash_reports(directory);
    Ok(path)
}

fn prune_crash_reports(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut reports: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".log"))
        })
        .collect();
    // Names start with a UTC timestamp, so name order is age order.
    reports.sort();
    let excess = reports.len().saturating_sub(MAX_CRASH_REPORTS);
    for report in &reports[..excess] {
        let _ = std::fs::remove_file(report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_reports_are_pruned_oldest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        for day in 10..25 {
            std::fs::write(
                dir.path()
                    .join(format!("crash-202001{day}T000000Z-1-0.log")),
                "",
            )
            .expect("write old report");
        }
        std::fs::write(dir.path().join("shale.log"), "").expect("write log");

        let newest = write_crash_report(dir.path(), 0, "summary line").expect("write report");
        let text = std::fs::read_to_string(&newest).expect("read report");
        assert!(
            text.contains("summary line") && text.contains("Backtrace:"),
            "{text}"
        );

        let remaining = std::fs::read_dir(dir.path()).expect("read dir").count();
        assert_eq!(remaining, MAX_CRASH_REPORTS + 1, "reports plus shale.log");
        assert!(newest.exists());
        assert!(!dir.path().join("crash-20200110T000000Z-1-0.log").exists());
    }

    #[test]
    fn write_crash_report_succeeds_under_active_file_log_layer() {
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(RotatingLog::open(dir.path()).expect("open log"));
        let layer = super::super::log_file::FileLogLayer::new(Arc::clone(&log)).with_filter(
            tracing_subscriber::filter::filter_fn(super::super::log_file::is_recorded_in_log_file),
        );
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            let report =
                write_crash_report(dir.path(), 0, "panic hook test").expect("write report");
            assert!(report.exists());
            // Re-entrancy suppression guard must be released after write_crash_report returns.
            tracing::warn!(
                target: "shale_app::diagnostics",
                "logged after crash report"
            );
        });
        let text = std::fs::read_to_string(log.path()).expect("read log");
        assert!(text.contains("logged after crash report"), "{text}");
    }
}
