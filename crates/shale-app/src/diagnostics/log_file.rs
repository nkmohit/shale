//! Size-bounded log file and the `tracing` layer that feeds it.

use std::cell::Cell;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

use super::create_private_dir;
#[cfg(not(windows))]
use super::private_file_options;
use super::redact::{WITHHELD, summarize_error};

/// Size at which `shale.log` is rotated.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// Rotated files kept next to `shale.log` (`shale.1.log` is the newest).
const ROTATED_LOG_COUNT: usize = 2;

/// Text fields holding identifiers or fixed labels, written verbatim.
const PLAIN_TEXT_FIELDS: &[&str] = &[
    "message",
    "action",
    "backend",
    "context",
    "conversation_id",
    "message_id",
    "provider",
    "server",
    "server_id",
    "shortcut",
];

/// Text fields holding error descriptions, reduced by [`summarize_error`].
const ERROR_FIELDS: &[&str] = &["error", "reason"];

thread_local! {
    /// Non-zero while the current thread is already inside [`FileLogLayer::on_event`],
    /// [`RotatingLog`] I/O, or crash-report creation. Re-entrant `tracing` events emitted
    /// synchronously (for example non-ACL Windows filesystem warnings during log rotation
    /// or panic-hook crash reports) are dropped by [`FileLogLayer`] instead of deadlocking
    /// on the non-reentrant [`RotatingLog::open`] mutex.
    static FILE_LOG_REENTRANCY_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// RAII guard that decrements [`FILE_LOG_REENTRANCY_DEPTH`] on scope exit or unwind.
pub(super) struct FileLogReentrancyGuard;

impl Drop for FileLogReentrancyGuard {
    fn drop(&mut self) {
        FILE_LOG_REENTRANCY_DEPTH.with(|depth| {
            depth.set(depth.get().saturating_sub(1));
        });
    }
}

/// Marks the current thread as inside log/crash I/O so any synchronous `tracing` event
/// emitted on this thread returns immediately from [`FileLogLayer::on_event`].
pub(super) fn suppress_reentrant_file_log() -> FileLogReentrancyGuard {
    FILE_LOG_REENTRANCY_DEPTH.with(|depth| {
        depth.set(depth.get().saturating_add(1));
    });
    FileLogReentrancyGuard
}

/// Enters [`FileLogLayer::on_event`] if the current thread is not already writing to
/// the log or a crash report; returns `None` to drop re-entrant events without locking.
fn try_enter_file_log_layer() -> Option<FileLogReentrancyGuard> {
    FILE_LOG_REENTRANCY_DEPTH.with(|depth| {
        if depth.get() > 0 {
            return None;
        }
        depth.set(1);
        Some(FileLogReentrancyGuard)
    })
}

/// Selects Shale's own events at `INFO` and above.
///
/// Dependencies are excluded because nobody here controls what they log; HTTP
/// crates in particular can include headers and URLs.
pub(super) fn is_recorded_in_log_file(metadata: &Metadata<'_>) -> bool {
    let crate_name = metadata.target().split("::").next().unwrap_or_default();
    *metadata.level() <= Level::INFO && (crate_name == "shale" || crate_name.starts_with("shale_"))
}

struct OpenLog {
    file: File,
    bytes: u64,
}

/// An append-only `shale.log` that rotates once it reaches a size limit.
///
/// Lines are written without buffering, so they survive an abort or
/// `process::exit` immediately afterwards.
pub struct RotatingLog {
    directory: PathBuf,
    max_bytes: u64,
    open: Mutex<OpenLog>,
}

impl RotatingLog {
    /// Opens (creating if needed) `shale.log` inside `directory`.
    pub fn open(directory: &Path) -> std::io::Result<Self> {
        Self::with_max_bytes(directory, MAX_LOG_BYTES)
    }

    fn with_max_bytes(directory: &Path, max_bytes: u64) -> std::io::Result<Self> {
        create_private_dir(directory)?;
        let open = Self::open_file(&directory.join("shale.log"))?;
        Ok(Self {
            directory: directory.to_path_buf(),
            max_bytes,
            open: Mutex::new(open),
        })
    }

    fn open_file(path: &Path) -> std::io::Result<OpenLog> {
        #[cfg(windows)]
        let file = shale_store::windows_acl::open_or_create_private_file_append(path)?;
        #[cfg(not(windows))]
        let file = private_file_options()
            .create(true)
            .append(true)
            .open(path)?;
        let bytes = file.metadata()?.len();
        Ok(OpenLog { file, bytes })
    }

    /// Directory holding the log and crash reports.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Path of the active log file.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.directory.join("shale.log")
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        self.directory.join(format!("shale.{index}.log"))
    }

    /// Appends one timestamped line. Control characters are replaced so that a
    /// logged value cannot forge further lines.
    pub fn write_line(&self, level: &str, target: &str, text: &str) {
        let guard = self.open.lock().unwrap_or_else(|e| e.into_inner());
        self.append(guard, level, target, text);
    }

    /// Like [`Self::write_line`], but gives up when the log is in use.
    ///
    /// The panic hook uses this: the panicking thread may already hold the lock.
    pub(super) fn try_write_line(&self, level: &str, target: &str, text: &str) {
        let guard = match self.open.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        self.append(guard, level, target, text);
    }

    fn append(&self, open: MutexGuard<'_, OpenLog>, level: &str, target: &str, text: &str) {
        self.append_with_opener(open, level, target, text, Self::open_file);
    }

    fn append_with_opener(
        &self,
        mut open: MutexGuard<'_, OpenLog>,
        level: &str,
        target: &str,
        text: &str,
        open_file: impl FnOnce(&Path) -> std::io::Result<OpenLog>,
    ) {
        let _reentrancy_guard = suppress_reentrant_file_log();
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut line = format!("{timestamp} {level:>5} {target}: ");
        line.extend(text.chars().map(|c| if c.is_control() { ' ' } else { c }));
        line.push('\n');

        let line_bytes = line.len() as u64;
        if open.bytes > 0 && open.bytes + line_bytes > self.max_bytes {
            self.rotate_with(&mut open, open_file);
        }
        // There is nowhere left to report a failing log write, and a full disk
        // must not take the application down.
        if open.file.write_all(line.as_bytes()).is_ok() {
            open.bytes += line_bytes;
        }
    }

    fn rotate_with(
        &self,
        open: &mut OpenLog,
        open_file: impl FnOnce(&Path) -> std::io::Result<OpenLog>,
    ) {
        for index in (1..ROTATED_LOG_COUNT).rev() {
            let _ = std::fs::rename(self.rotated_path(index), self.rotated_path(index + 1));
        }
        let renamed = std::fs::rename(self.path(), self.rotated_path(1));
        if renamed.is_ok()
            && let Ok(fresh) = open_file(&self.path())
        {
            *open = fresh;
            return;
        }
        // Windows refuses to rename a file another Shale instance has open.
        // Truncating keeps the size bound at the cost of older lines.
        if open.file.set_len(0).is_ok() {
            open.bytes = 0;
        }
    }
}

/// Writes events selected by [`is_recorded_in_log_file`] to a [`RotatingLog`].
pub(super) struct FileLogLayer {
    log: Arc<RotatingLog>,
}

impl FileLogLayer {
    pub(super) fn new(log: Arc<RotatingLog>) -> Self {
        Self { log }
    }
}

impl<S: Subscriber> Layer<S> for FileLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(_reentrancy_guard) = try_enter_file_log_layer() else {
            return;
        };
        let mut line = LineVisitor::default();
        event.record(&mut line);
        let metadata = event.metadata();
        self.log.write_line(
            metadata.level().as_str(),
            metadata.target(),
            &format!("{}{}", line.message, line.fields),
        );
    }
}

/// Renders event fields, withholding any text field that is not listed above.
#[derive(Default)]
struct LineVisitor {
    message: String,
    fields: String,
}

impl LineVisitor {
    fn record_text(&mut self, field: &Field, text: &str) {
        let name = field.name();
        if name == "message" {
            self.message.push_str(text);
        } else if PLAIN_TEXT_FIELDS.contains(&name) {
            let _ = write!(self.fields, " {name}={text}");
        } else if ERROR_FIELDS.contains(&name) {
            let _ = write!(self.fields, " {name}={}", summarize_error(text));
        } else {
            let _ = write!(self.fields, " {name}={WITHHELD}");
        }
    }

    fn record_number(&mut self, field: &Field, value: impl std::fmt::Display) {
        let _ = write!(self.fields, " {}={value}", field.name());
    }
}

impl Visit for LineVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_number(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_number(field, value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_number(field, value);
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.record_number(field, value);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.record_number(field, value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_number(field, value);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_text(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_text(field, &format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt as _;

    fn logged(emit: impl FnOnce()) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(RotatingLog::open(dir.path()).expect("open log"));
        let layer = FileLogLayer::new(Arc::clone(&log)).with_filter(
            tracing_subscriber::filter::filter_fn(is_recorded_in_log_file),
        );
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), emit);
        std::fs::read_to_string(log.path()).expect("read log")
    }

    #[test]
    fn log_file_keeps_diagnostics_but_not_values() {
        let text = logged(|| {
            tracing::error!(
                context = "Failed to save message",
                error = %"serialization error: invalid type: string \"my diary\"",
                path = %"/home/someone/diary.md",
                attempts = 3_u64,
                "SQLite persistence failed"
            );
            tracing::debug!("payload my diary");
            tracing::warn!(target: "hyper::proto", "authorization: Bearer my diary");
        });
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("SQLite persistence failed"), "{text}");
        assert!(text.contains("context=Failed to save message"), "{text}");
        assert!(text.contains("error=serialization error"), "{text}");
        assert!(text.contains("attempts=3"), "{text}");
        assert!(!text.contains("diary"), "{text}");
    }

    #[test]
    fn a_logged_value_cannot_forge_a_second_line() {
        let text = logged(|| tracing::warn!(server = "a\n2026 ERROR forged", "tool skipped"));
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    #[test]
    fn rotation_bounds_the_number_and_size_of_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = RotatingLog::with_max_bytes(dir.path(), 400).expect("open log");
        for index in 0..60 {
            log.write_line("INFO", "shale::test", &format!("line {index}"));
        }
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                let entry = entry.expect("dir entry");
                assert!(entry.metadata().expect("metadata").len() <= 400);
                entry.file_name().to_string_lossy().into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["shale.1.log", "shale.2.log", "shale.log"]);
        let newest = std::fs::read_to_string(log.path()).expect("read log");
        assert!(newest.contains("line 59"), "{newest}");
    }

    #[test]
    fn reentrant_tracing_warn_during_log_event_and_rotation_does_not_deadlock() {
        use std::fmt;
        use std::sync::mpsc;
        use std::time::Duration;

        struct ReentrantDebug;
        impl fmt::Debug for ReentrantDebug {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                tracing::warn!(
                    target: "shale_store::windows_acl",
                    "nested warning during event formatting"
                );
                f.write_str("outer-debug")
            }
        }

        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let dir = tempfile::tempdir().expect("tempdir");
            let log = Arc::new(RotatingLog::with_max_bytes(dir.path(), 200).expect("open log"));
            let layer = FileLogLayer::new(Arc::clone(&log)).with_filter(
                tracing_subscriber::filter::filter_fn(is_recorded_in_log_file),
            );
            tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
                // 1. Nested tracing::warn! emitted synchronously inside FileLogLayer::on_event.
                tracing::info!(
                    target: "shale_app::diagnostics",
                    detail = ?ReentrantDebug,
                    "outer event before rotation"
                );

                // 2. Fill log so the next line triggers rotation, then emit a synchronous
                //    tracing::warn! from inside rotate_with while `self.open` is locked —
                //    exact deadlock path for non-ACL Windows filesystems.
                let padding = "x".repeat(160);
                log.write_line("INFO", "shale::test", &padding);
                {
                    let guard = log.open.lock().expect("lock log");
                    log.append_with_opener(
                        guard,
                        "INFO",
                        "shale::test",
                        "trigger rotation",
                        |path| {
                            tracing::warn!(
                                target: "shale_store::windows_acl",
                                "filesystem does not support persistent Windows ACLs; skipping owner-only DACL"
                            );
                            RotatingLog::open_file(path)
                        },
                    );
                }

                // 3. Emitting a tracing::warn! inside suppress_reentrant_file_log() while
                //    `self.open` is held on the same thread (panic hook + write_crash_report).
                {
                    let _held = log.open.lock().expect("hold log lock");
                    let _suppressed = suppress_reentrant_file_log();
                    tracing::warn!(
                        target: "shale_store::windows_acl",
                        "crash report warning while mutex held"
                    );
                }

                // 4. After all nested scopes exit, normal logging still works.
                tracing::warn!(
                    target: "shale_store::windows_acl",
                    "post-rotation normal warning"
                );
            });

            assert!(
                log.rotated_path(1).exists(),
                "rotation should have created shale.1.log"
            );
            let active = std::fs::read_to_string(log.path()).expect("read active log");
            assert!(active.contains("trigger rotation"), "{active}");
            assert!(active.contains("post-rotation normal warning"), "{active}");
            assert!(
                !active.contains("nested warning during event formatting"),
                "{active}"
            );
            assert!(
                !active.contains("crash report warning while mutex held"),
                "{active}"
            );
            let _ = done_tx.send(());
        });

        assert!(
            done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "re-entrant tracing::warn! deadlocked FileLogLayer/RotatingLog"
        );
        handle.join().expect("worker thread panicked");
    }

    #[test]
    fn reentrancy_guard_recovers_after_unwind_inside_on_event() {
        use std::fmt;

        struct PanickingDebug;
        impl fmt::Debug for PanickingDebug {
            fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("boom inside event formatting");
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(RotatingLog::open(dir.path()).expect("open log"));
        let layer = FileLogLayer::new(Arc::clone(&log)).with_filter(
            tracing_subscriber::filter::filter_fn(is_recorded_in_log_file),
        );
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            let panicked = std::panic::catch_unwind(|| {
                tracing::info!(
                    target: "shale_app::diagnostics",
                    boom = ?PanickingDebug,
                    "should unwind"
                );
            });
            assert!(panicked.is_err());

            tracing::info!(target: "shale_app::diagnostics", "recovered after unwind");
        });

        let text = std::fs::read_to_string(log.path()).expect("read log");
        assert!(text.contains("recovered after unwind"), "{text}");
    }
}
