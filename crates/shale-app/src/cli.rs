//! Lightweight zero-dependency command-line argument parser and startup
//! database path validation / recovery helpers for the `shale` binary.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shale_core::{CoreEvent, NotificationLevel, SecretStore};
use shale_store::secrets::{
    IntegrityCheckOutcome, SecretBackendStatus, is_corrupt_store_error, is_locked_store_error,
};
use shale_store::{Store, StoreError, StoreResult};

pub use crate::recovery::{DamagedDatabaseError, DbRecoveryNotice, StartupNotice};
use crate::recovery::{
    HistoryLoss, StartupLock, StartupLockError, finish_interrupted_recovery,
    pending_recovery_notices, recover_damaged_database, refuse_to_hide_kept_original,
};

/// Application version string reported by `--version`.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parsed runtime options when launching Shale.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CliConfig {
    /// Custom SQLite database path (`--db <path>`). When `None`, uses
    /// [`default_db_path`].
    pub db_path: Option<PathBuf>,
    /// Launch in borderless centered 680 px Quick-Ask floating window mode (`--quick-ask`).
    pub quick_ask: bool,
    /// Populate showcase demo conversations when starting up (`--demo-seed`).
    pub demo_seed: bool,
}

impl CliConfig {
    /// Resolves the effective database path (`--db` override or OS user data directory).
    #[must_use]
    pub fn resolved_db_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .or_else(default_db_path)
            .unwrap_or_else(|| PathBuf::from("shale.db"))
    }
}

/// Top-level action produced by parsing CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Run(CliConfig),
    PrintHelp,
    PrintVersion,
}

/// Returns the default OS database path (`<data_dir>/shale/shale.db`), matching
/// [`shale_store::db::default_db_path`] consistently across Linux, macOS, and
/// Windows (`%APPDATA%\shale\shale.db`).
#[must_use]
pub fn default_db_path() -> Option<PathBuf> {
    shale_store::db::default_db_path()
        .or_else(|| dirs::data_local_dir().map(|dir| dir.join("shale").join("shale.db")))
}

/// Prefix of the settings that record dismissed startup notices.
const ACKNOWLEDGED_NOTICE_SETTING_PREFIX: &str = "startup.acknowledged_notice.";

/// Records that the user dismissed the startup notice `id`.
///
/// # Errors
///
/// Fails when the setting cannot be written.
pub fn acknowledge_startup_notice(store: &Store, id: &str) -> StoreResult<()> {
    store.set_setting(&format!("{ACKNOWLEDGED_NOTICE_SETTING_PREFIX}{id}"), "1")
}

/// Whether the user dismissed the startup notice `id`. Errors count as no.
pub(crate) fn startup_notice_is_acknowledged(store: &Store, id: &str) -> bool {
    store
        .get_setting(&format!("{ACKNOWLEDGED_NOTICE_SETTING_PREFIX}{id}"))
        .is_ok_and(|acknowledged| acknowledged.is_some())
}

/// Formatted CLI usage help text.
#[must_use]
pub fn help_text() -> String {
    format!(
        "Shale {APP_VERSION} — GPU-native, local-first AI desktop client\n\
         \n\
         USAGE:\n\
             shale [OPTIONS]\n\
         \n\
         OPTIONS:\n\
             --db <PATH>     Use a custom SQLite database file (or :memory:)\n\
             --quick-ask     Launch the centered 680px Quick-Ask floating window\n\
             --demo-seed     Seed showcase conversations if the database is empty\n\
             -h, --help      Print this help message and exit\n\
             -V, --version   Print version information and exit\n"
    )
}

/// Formatted version line.
#[must_use]
pub fn version_text() -> String {
    format!("shale {APP_VERSION}")
}

/// Validates a raw `--db` argument string before turning it into a [`PathBuf`].
///
/// Rejects empty or whitespace-only values, embedded NUL bytes, flag-like tokens
/// (`--quick-ask`, `-h`, etc.), trailing directory separators, and existing
/// directories. The special SQLite in-memory marker `:memory:` is permitted.
pub fn validate_db_path_arg(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("empty path provided to --db".to_owned());
    }
    if raw.trim().is_empty() {
        return Err("whitespace-only path provided to --db".to_owned());
    }
    if raw.contains('\0') {
        return Err("invalid path provided to --db: contains NUL byte".to_owned());
    }
    if raw == ":memory:" {
        return Ok(PathBuf::from(raw));
    }
    if raw.starts_with('-') {
        return Err(format!(
            "invalid path `{raw}` provided to --db: looks like a CLI flag (prefix relative filenames with `./`)"
        ));
    }
    if raw == "." || raw == ".." || raw.ends_with('/') || raw.ends_with('\\') {
        return Err(format!(
            "invalid path `{raw}` provided to --db: expected a SQLite file path, not a directory"
        ));
    }

    let path = PathBuf::from(raw);
    validate_db_path(&path)?;
    Ok(path)
}

/// Validates a resolved database [`Path`] prior to opening SQLite.
pub fn validate_db_path(path: &Path) -> Result<(), String> {
    if path.as_os_str() == ":memory:" {
        return Ok(());
    }
    if path.as_os_str().is_empty() {
        return Err("database path cannot be empty".to_owned());
    }
    if let Some(as_str) = path.to_str() {
        if as_str.trim().is_empty() {
            return Err("database path cannot be whitespace-only".to_owned());
        }
        if as_str.contains('\0') {
            return Err("database path contains an invalid NUL byte".to_owned());
        }
        if as_str == "." || as_str == ".." || as_str.ends_with('/') || as_str.ends_with('\\') {
            return Err(format!(
                "database path `{}` points to a directory; specify a SQLite file path",
                path.display()
            ));
        }
    }
    if path.is_dir() {
        return Err(format!(
            "database path `{}` is an existing directory; specify a SQLite file path",
            path.display()
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && parent.exists()
        && !parent.is_dir()
    {
        return Err(format!(
            "parent path `{}` for database `{}` is not a directory",
            parent.display(),
            path.display()
        ));
    }
    Ok(())
}

/// Parses command-line arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cfg = CliConfig::default();
    let mut iter = args.into_iter();

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--quick-ask" => cfg.quick_ask = true,
            "--demo-seed" => cfg.demo_seed = true,
            "--db" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path value after --db".to_owned())?;
                let validated = validate_db_path_arg(value.as_ref())?;
                cfg.db_path = Some(validated);
            }
            other if other.starts_with("--db=") => {
                let path = &other["--db=".len()..];
                let validated = validate_db_path_arg(path)?;
                cfg.db_path = Some(validated);
            }
            unknown => {
                return Err(format!(
                    "unknown argument `{unknown}` (run `shale --help` for usage)"
                ));
            }
        }
    }

    Ok(CliAction::Run(cfg))
}

/// Result of opening the application SQLite [`Store`] with startup validation
/// and recovery of damaged databases.
pub struct OpenedStore {
    pub store: Arc<Store>,
    /// Set when this start recovered the database.
    pub recovery_notice: Option<DbRecoveryNotice>,
    /// What the user has to be told, from this start or an earlier one.
    pub notices: Vec<StartupNotice>,
}

impl OpenedStore {
    fn new(store: Store, recovery_notice: Option<DbRecoveryNotice>) -> Self {
        Self {
            notices: pending_recovery_notices(&store),
            store: Arc::new(store),
            recovery_notice,
        }
    }
}

/// How long a start waits for another one that is opening or recovering the same
/// database. No window is visible yet, so a longer wait would look like a hang.
const STARTUP_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Opens the SQLite [`Store`] at `db_path` with fast O(1) startup validation and
/// recovery that keeps the user's data:
/// - Rejects invalid/directory paths cleanly with an actionable error.
/// - Checks the 16-byte SQLite file header on regular files before opening.
/// - Does NOT run a synchronous full-DB `PRAGMA quick_check` on startup (that
///   runs throttled in the background after the first frame).
/// - On an invalid header or genuine on-disk corruption (`SQLITE_CORRUPT`,
///   `SQLITE_NOTADB`), copies every readable row into a new database, moves the
///   damaged files aside, and reports both in a [`DbRecoveryNotice`].
/// - Fails with [`DamagedDatabaseError`], changing nothing, when a conversation or
///   message could not be read or may be missing, or when the database is missing but a damaged original from an
///   earlier recovery is next to it. Ask the user before calling
///   [`open_store_accepting_history_loss`].
/// - Does all of this under a lock, and first repairs a recovery that a crash
///   interrupted. Stops with a message when another process keeps the lock.
/// - Surfaces clear recovery instructions for locked, newer-schema,
///   permission-denied, or non-corruption errors without destroying user data or
///   panicking.
pub fn open_store_with_recovery(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<OpenedStore> {
    open_store_within(
        db_path,
        secrets,
        HistoryLoss::AskFirst,
        STARTUP_LOCK_TIMEOUT,
    )
}

/// Like [`open_store_with_recovery`], but starts without the part of the old
/// history that is unreadable. The damaged files are still kept.
///
/// Only call this after the user agreed to it.
pub fn open_store_accepting_history_loss(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<OpenedStore> {
    open_store_within(
        db_path,
        secrets,
        HistoryLoss::Accepted,
        STARTUP_LOCK_TIMEOUT,
    )
}

pub(crate) fn open_store_within(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
    history_loss: HistoryLoss,
    lock_timeout: Duration,
) -> anyhow::Result<OpenedStore> {
    validate_db_path(db_path).map_err(|msg| anyhow::anyhow!("{msg}"))?;

    if db_path.as_os_str() == ":memory:" {
        let no_lock = Err(io::ErrorKind::Unsupported.into());
        return open_database_files(db_path, secrets, history_loss, &no_lock);
    }

    // Held until the database is open. Without it, a second start could create an
    // empty database while the first one is exchanging the files, or replace the
    // database that the first one has just recovered.
    let lock = match StartupLock::acquire(db_path, lock_timeout) {
        Ok(lock) => Ok(lock),
        Err(StartupLockError::Busy) => anyhow::bail!(
            "Another Shale is opening or recovering the database at `{}`. Recovering a large database can take minutes. Wait until its window appears, then try again, or launch with `--db <other-path>`",
            db_path.display()
        ),
        // A healthy database still opens, but no file is moved without the lock.
        Err(StartupLockError::Unavailable(err)) => {
            tracing::debug!(error = %err, "cannot lock the database for startup");
            Err(err)
        }
    };
    finish_interrupted_recovery(db_path, &lock)?;
    if history_loss == HistoryLoss::AskFirst {
        refuse_to_hide_kept_original(db_path)?;
    }
    open_database_files(db_path, secrets, history_loss, &lock)
}

/// Opens the database, and recovers it first if it is damaged.
fn open_database_files(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
    history_loss: HistoryLoss,
    lock: &Result<StartupLock, io::Error>,
) -> anyhow::Result<OpenedStore> {
    let is_memory = db_path.as_os_str() == ":memory:";
    let recover = |reason: &str, secrets| {
        let notice = recover_damaged_database(db_path, reason, history_loss, lock)?;
        let store = Store::open(db_path, secrets).map_err(|err| {
            anyhow::anyhow!(
                "quarantined corrupt database to `{}` but failed to open the recovered database at `{}`: {err}",
                notice.quarantine_path.display(),
                db_path.display()
            )
        })?;
        Ok(OpenedStore::new(store, Some(notice)))
    };

    // Check the 16-byte SQLite file header on regular files before opening SQLite
    // so that an obviously non-SQLite file and its `-wal`/`-shm` sidecars are
    // recovered before SQLite can unlink or modify them.
    // Symlinks are intentionally skipped here so `Store::open` enforces symlink rejection.
    let is_regular_file = !is_memory
        && std::fs::symlink_metadata(db_path)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false);
    if is_regular_file && let Some(reason) = invalid_header_reason(db_path) {
        return recover(reason, secrets);
    }

    match Store::open(db_path, Arc::clone(&secrets)) {
        Ok(store) => Ok(OpenedStore::new(store, None)),
        Err(err) if is_regular_file && is_corrupt_store_error(&err) => {
            recover(&err.to_string(), secrets)
        }
        Err(err) if is_locked_store_error(&err) => Err(anyhow::anyhow!(
            "database at `{}` is currently locked by another process ({err}). Close other Shale instances or launch with `--db <other-path>`",
            db_path.display()
        )),
        Err(StoreError::SchemaTooNew { found, supported }) => Err(anyhow::anyhow!(
            "database at `{}` uses schema v{found}, which is newer than supported v{supported}. Upgrade Shale or launch with `--db <other-path>`",
            db_path.display()
        )),
        Err(err) => Err(anyhow::anyhow!(
            "cannot open database at `{}`: {err}. Verify file permissions and parent directory, or launch with `--db <writable-file>`",
            db_path.display()
        )),
    }
}

/// Explains why the file cannot be a usable SQLite database, judging only by its
/// first bytes. Unreadable files return `None` so that opening reports the error.
fn invalid_header_reason(db_path: &Path) -> Option<&'static str> {
    use std::io::Read as _;

    const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
    let mut header = [0u8; 16];
    let bytes_read = std::fs::File::open(db_path)
        .and_then(|mut file| file.read(&mut header))
        .ok()?;
    if bytes_read == 0 {
        // SQLite treats an empty file as new and deletes the WAL next to it.
        let wal = append_path_suffix(db_path, "-wal");
        let has_wal_data = std::fs::metadata(wal).is_ok_and(|meta| meta.len() > 0);
        return has_wal_data.then_some("file is empty but its write-ahead log is not");
    }
    (&header != SQLITE_HEADER).then_some("file is not a valid SQLite 3 database header")
}

/// Adjusts [`CoreEvent::Notification`] messages when Shale is running with a
/// volatile in-memory secret store so saving an API key never falsely claims
/// durable keychain persistence.
#[must_use]
pub fn adjust_event_for_secret_status(
    event: CoreEvent,
    status: Option<&SecretBackendStatus>,
) -> CoreEvent {
    let Some(backend) = status else {
        return event;
    };
    if !backend.is_volatile() {
        return event;
    }

    match event {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            message,
        } if title == "API Key Saved" => CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title: "API Key Saved (Session Only)".to_owned(),
            message: format!(
                "{message} OS keychain is unavailable — this key is held in volatile memory only and will be lost on restart. Set the provider environment variable (e.g. OPENAI_API_KEY, ANTHROPIC_API_KEY) for persistent storage."
            ),
        },
        other => other,
    }
}

/// Builds a [`CoreEvent::SecretStoreStatusChanged`] event from a resolved
/// [`SecretBackendStatus`] so the UI reflects volatile session-only storage honestly.
#[must_use]
pub fn secret_store_status_event(status: &SecretBackendStatus) -> CoreEvent {
    CoreEvent::SecretStoreStatusChanged {
        volatile: status.is_volatile(),
        reason: status.fallback_reason().map(str::to_owned),
    }
}

/// Builds an optional [`CoreEvent::Notification`] for the outcome of a
/// background SQLite integrity check.
///
/// Healthy and throttled-skip checks produce `None`. Automatically repaired
/// index inconsistencies emit an informational notice, and unresolved findings
/// emit a warning advising the user without moving or deleting their database.
#[must_use]
pub fn integrity_check_notification(
    db_path: &Path,
    outcome: &IntegrityCheckOutcome,
) -> Option<CoreEvent> {
    match outcome {
        IntegrityCheckOutcome::Skipped | IntegrityCheckOutcome::Healthy => None,
        IntegrityCheckOutcome::Repaired { .. } => Some(CoreEvent::Notification {
            level: NotificationLevel::Info,
            title: "Database Index Repaired".to_owned(),
            message: format!(
                "A minor SQLite index inconsistency in {} was automatically repaired via REINDEX without losing any data.",
                db_path.display()
            ),
        }),
        IntegrityCheckOutcome::NeedsUserAttention { detail } => Some(CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title: "Database Integrity Warning".to_owned(),
            message: format!(
                "Background integrity check found an issue in {} ({detail}) that could not be repaired automatically. Your database has not been moved or modified. Back up this file before resetting, or launch with `--db <other-path>`.",
                db_path.display()
            ),
        }),
    }
}

/// Environment variable read by `shale` to emit a first-frame readiness sentinel
/// file for `shale-bench compare`.
pub const BENCH_READY_FILE_ENV: &str = "SHALE_BENCH_READY_FILE";

/// Returns the benchmark readiness sentinel path configured in
/// [`BENCH_READY_FILE_ENV`], or `None` when unset or empty.
#[must_use]
pub fn bench_ready_file_from_env() -> Option<PathBuf> {
    std::env::var_os(BENCH_READY_FILE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Writes the benchmark first-frame readiness sentinel file, creating missing
/// parent directories if needed.
pub fn write_bench_ready_file(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = append_path_suffix(path, &format!(".tmp.{}", std::process::id()));
    if std::fs::write(&tmp, b"ready\n").is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, b"ready\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_all_flags() {
        assert_eq!(
            parse_args(Vec::<&str>::new()),
            Ok(CliAction::Run(CliConfig::default()))
        );
        assert_eq!(parse_args(["--help"]), Ok(CliAction::PrintHelp));
        assert_eq!(parse_args(["-h"]), Ok(CliAction::PrintHelp));
        assert_eq!(parse_args(["--version"]), Ok(CliAction::PrintVersion));
        assert_eq!(parse_args(["-V"]), Ok(CliAction::PrintVersion));

        assert_eq!(
            parse_args(["--db", "/tmp/test.db", "--quick-ask", "--demo-seed"]),
            Ok(CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from("/tmp/test.db")),
                quick_ask: true,
                demo_seed: true,
            }))
        );

        assert_eq!(
            parse_args(["--db=:memory:"]),
            Ok(CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from(":memory:")),
                quick_ask: false,
                demo_seed: false,
            }))
        );
    }

    #[test]
    fn rejects_invalid_arguments() {
        assert!(parse_args(["--db"]).is_err());
        assert!(parse_args(["--db="]).is_err());
        assert!(parse_args(["--db", ""]).is_err());
        assert!(parse_args(["--db", "   \t  "]).is_err());
        assert!(parse_args(["--db=   "]).is_err());
        assert!(parse_args(["--db", "--quick-ask"]).is_err());
        assert!(parse_args(["--db", "-h"]).is_err());
        assert!(parse_args(["--db=--demo-seed"]).is_err());
        assert!(parse_args(["--db", "/tmp/some-dir/"]).is_err());
        assert!(parse_args(["--db", "."]).is_err());
        assert!(parse_args(["--db", ".."]).is_err());
        assert!(parse_args(["--unknown-flag"]).is_err());
    }

    #[test]
    fn default_db_path_matches_store_crate() {
        assert_eq!(default_db_path(), shale_store::db::default_db_path());
    }

    #[test]
    fn write_bench_ready_file_creates_parent_and_writes_sentinel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ready = dir.path().join("nested").join("ready_run_1.flag");
        write_bench_ready_file(&ready).expect("write ready sentinel");
        let content = std::fs::read_to_string(&ready).expect("read ready sentinel");
        assert_eq!(content, "ready\n");
    }
}
