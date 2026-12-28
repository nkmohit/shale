//! Diagnostics that survive launches without a terminal.
//!
//! Finder, Start menu, and `.desktop` launches discard terminal output, so Shale also
//! writes two kinds of files into its log directory (see [`log_directory`]):
//!
//! - `shale.log`, a small rotating log of Shale's own `INFO` and above events.
//! - `crash-<UTC time>-<pid>-<n>.log`, one report per panic with a backtrace.
//!
//! These files are meant to be attached to public bug reports. They must never
//! contain API keys or conversation text, so everything written here goes
//! through the deny-by-default rules in [`redact`]. The console log on stdout does not.

mod crash;
mod log_file;
pub mod redact;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

pub use crash::{PanicNotice, install_panic_hook, subscribe_panic_notices};
pub use log_file::RotatingLog;

use log_file::{FileLogLayer, is_recorded_in_log_file};

/// Overrides the log directory (used by tests and isolated profiles).
pub const LOG_DIR_ENV: &str = "SHALE_LOG_DIR";

/// Creates `path` and its parents with owner-only permissions (`0o700` on Unix,
/// protected owner-only DACL on Windows).
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        shale_store::windows_acl::create_private_dir_all(path)
    }
    #[cfg(not(windows))]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(path)
    }
}

/// Options for diagnostics files, readable only by the current user on Unix.
#[cfg(not(windows))]
fn private_file_options() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
}

/// Candidate log directories in order of preference.
///
/// The data directory comes first. The per-user cache directory is the fallback
/// because an unwritable data directory is itself a common fatal startup error,
/// and that error still has to reach a log file.
fn log_directory_candidates(override_dir: Option<OsString>) -> Vec<PathBuf> {
    if let Some(dir) = override_dir.filter(|dir| !dir.is_empty()) {
        return vec![PathBuf::from(dir)];
    }
    [dirs::data_local_dir(), dirs::cache_dir()]
        .into_iter()
        .flatten()
        .map(|dir| dir.join("shale").join("logs"))
        .collect()
}

/// Opens `shale.log` in the first candidate directory that accepts it.
fn open_first_writable(candidates: &[PathBuf]) -> Option<RotatingLog> {
    candidates.iter().find_map(|dir| {
        RotatingLog::open(dir)
            .map_err(|err| {
                // The subscriber is not installed yet, so stderr is all there is.
                eprintln!("shale: cannot write logs to {}: {err}", dir.display());
            })
            .ok()
    })
}

/// Process-wide diagnostics sinks installed by [`init`].
#[derive(Clone, Default)]
pub struct Diagnostics {
    log: Option<Arc<RotatingLog>>,
}

impl Diagnostics {
    /// Wraps an already opened log, without installing any global state.
    #[must_use]
    pub fn with_log(log: Arc<RotatingLog>) -> Self {
        Self { log: Some(log) }
    }

    /// Path of the active log file, or `None` when no directory was writable.
    #[must_use]
    pub fn log_path(&self) -> Option<PathBuf> {
        self.log.as_ref().map(|log| log.path())
    }

    /// Writes a fatal startup error straight to the log file.
    ///
    /// Startup messages are composed by Shale and carry the database path and
    /// recovery advice the user needs, so they are kept apart from quoted values.
    pub fn record_startup_error(&self, message: &str) {
        if let Some(log) = &self.log {
            log.write_line(
                "ERROR",
                "shale::startup",
                &format!(
                    "fatal startup error: {}",
                    redact::remove_quoted_text(message)
                ),
            );
        }
    }
}

/// Installs console logging (stdout), the log file, and the panic hook for this process.
///
/// `RUST_LOG` only affects the console log. The log file keeps a fixed level so that a
/// debugging session cannot persist protocol payloads by accident.
#[must_use]
pub fn init() -> Diagnostics {
    let log =
        open_first_writable(&log_directory_candidates(std::env::var_os(LOG_DIR_ENV))).map(Arc::new);

    let console_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let file_layer = log.clone().map(|log| {
        FileLogLayer::new(log).with_filter(
            tracing_subscriber::filter::filter_fn(is_recorded_in_log_file)
                .with_max_level_hint(tracing::Level::INFO),
        )
    });
    // By default a failed write is reported with `eprintln!`, which panics
    // when stderr is gone too. Closing the terminal that launched Shale
    // breaks both, so any log line would then break the clean shutdown.
    let console_layer = tracing_subscriber::fmt::layer().log_internal_errors(false);
    tracing_subscriber::registry()
        .with(console_layer.with_filter(console_filter))
        .with(file_layer)
        .init();

    install_panic_hook(log.clone());
    if let Some(log) = &log {
        log.write_line(
            "INFO",
            "shale::startup",
            &format!(
                "Shale {} starting on {} {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        );
    }
    Diagnostics { log }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_directory_prefers_override_then_data_then_cache() {
        assert_eq!(
            log_directory_candidates(Some("custom-logs".into())),
            vec![PathBuf::from("custom-logs")]
        );
        let defaults = log_directory_candidates(Some(OsString::new()));
        assert_eq!(defaults, log_directory_candidates(None));
        if let Some(data_dir) = dirs::data_local_dir() {
            assert_eq!(defaults[0], data_dir.join("shale").join("logs"));
        }
    }

    #[test]
    fn unusable_data_directory_falls_back_to_the_next_candidate() {
        let root = tempfile::tempdir().expect("tempdir");
        let blocked = root.path().join("blocked");
        std::fs::write(&blocked, b"a file, not a directory").expect("write blocker");
        let fallback = root.path().join("cache").join("logs");

        let log = open_first_writable(&[blocked.join("logs"), fallback.clone()])
            .expect("fallback directory accepts the log");
        let diagnostics = Diagnostics::with_log(Arc::new(log));
        diagnostics
            .record_startup_error("cannot open `/x/shale.db`: invalid \"private text\" here");

        let text = std::fs::read_to_string(fallback.join("shale.log")).expect("read log");
        assert!(text.contains("cannot open `/x/shale.db`"), "{text}");
        assert!(!text.contains("private text"), "{text}");
    }
}
