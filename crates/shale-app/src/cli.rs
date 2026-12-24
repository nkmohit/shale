//! Lightweight zero-dependency command-line argument parser and startup
//! database path validation / recovery helpers for the `shale` binary.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use shale_core::{CoreEvent, NotificationLevel, SecretStore};
use shale_store::secrets::{
    IntegrityCheckOutcome, SecretBackendStatus, is_corrupt_store_error, is_locked_store_error,
};
use shale_store::{
    BackupReport, ExistingFile, PendingRestore, RestoreReport, Store, StoreError,
    backup_database_file, finish_pending_restore, restore_database_from_backup,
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
        resolve_db_path(self.db_path.as_deref())
    }
}

/// Resolves an optional `--db` override to a concrete database path.
#[must_use]
pub fn resolve_db_path(db_path: Option<&Path>) -> PathBuf {
    db_path
        .map(Path::to_path_buf)
        .or_else(default_db_path)
        .unwrap_or_else(|| PathBuf::from("shale.db"))
}

/// Top-level action produced by parsing CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Run(CliConfig),
    BackupDb {
        /// Optional `--db` override; `None` resolves to [`default_db_path`].
        db_path: Option<PathBuf>,
        /// Destination file path for the quiescent SQLite backup.
        dest_path: PathBuf,
        /// Whether `--overwrite` allows replacing a file at `dest_path`.
        existing: ExistingFile,
    },
    RestoreDb {
        /// Optional `--db` override; `None` resolves to [`default_db_path`].
        db_path: Option<PathBuf>,
        /// Source backup file path to verify and restore.
        source_path: PathBuf,
    },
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
             --db <PATH>          Use a custom SQLite database file (or :memory:)\n\
             --backup-db <PATH>   Write a checked copy of the database to a new file and exit.\n\
                                  It holds all chats unencrypted, but no API keys\n\
             --overwrite          Let --backup-db replace an existing file\n\
             --restore-db <PATH>  Replace the database with a backup and exit. Quit Shale first.\n\
                                  The previous database is kept next to it\n\
             --quick-ask          Launch the centered 680px Quick-Ask floating window\n\
             --demo-seed          Seed showcase conversations if the database is empty\n\
             -h, --help           Print this help message and exit\n\
             -V, --version        Print version information and exit\n"
    )
}

/// Formatted version line.
#[must_use]
pub fn version_text() -> String {
    format!("shale {APP_VERSION}")
}

fn validate_path_arg(flag: &str, raw: &str, allow_memory: bool) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err(format!("empty path provided to {flag}"));
    }
    if raw.trim().is_empty() {
        return Err(format!("whitespace-only path provided to {flag}"));
    }
    if raw.contains('\0') {
        return Err(format!(
            "invalid path provided to {flag}: contains NUL byte"
        ));
    }
    if raw == ":memory:" {
        if allow_memory {
            return Ok(PathBuf::from(raw));
        }
        return Err(format!(
            "invalid path `:memory:` provided to {flag}: expected a filesystem path"
        ));
    }
    if raw.starts_with('-') {
        return Err(format!(
            "invalid path `{raw}` provided to {flag}: looks like a CLI flag (prefix relative filenames with `./`)"
        ));
    }
    if raw == "." || raw == ".." || raw.ends_with('/') || raw.ends_with('\\') {
        return Err(format!(
            "invalid path `{raw}` provided to {flag}: expected a SQLite file path, not a directory"
        ));
    }

    let path = PathBuf::from(raw);
    validate_db_path(&path)?;
    Ok(path)
}

/// Validates a raw `--db` argument string before turning it into a [`PathBuf`].
///
/// Rejects empty or whitespace-only values, embedded NUL bytes, flag-like tokens
/// (`--quick-ask`, `-h`, etc.), trailing directory separators, and existing
/// directories. The special SQLite in-memory marker `:memory:` is permitted.
pub fn validate_db_path_arg(raw: &str) -> Result<PathBuf, String> {
    validate_path_arg("--db", raw, true)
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
    let mut backup_dest: Option<PathBuf> = None;
    let mut restore_source: Option<PathBuf> = None;
    let mut existing = ExistingFile::Keep;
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
            "--overwrite" => existing = ExistingFile::Replace,
            "--backup-db" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path value after --backup-db".to_owned())?;
                let validated = validate_path_arg("--backup-db", value.as_ref(), false)?;
                backup_dest = Some(validated);
            }
            other if other.starts_with("--backup-db=") => {
                let path = &other["--backup-db=".len()..];
                let validated = validate_path_arg("--backup-db", path, false)?;
                backup_dest = Some(validated);
            }
            "--restore-db" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path value after --restore-db".to_owned())?;
                let validated = validate_path_arg("--restore-db", value.as_ref(), false)?;
                restore_source = Some(validated);
            }
            other if other.starts_with("--restore-db=") => {
                let path = &other["--restore-db=".len()..];
                let validated = validate_path_arg("--restore-db", path, false)?;
                restore_source = Some(validated);
            }
            unknown => {
                return Err(format!(
                    "unknown argument `{unknown}` (run `shale --help` for usage)"
                ));
            }
        }
    }

    if existing == ExistingFile::Replace && backup_dest.is_none() {
        return Err("--overwrite can only be used with --backup-db".to_owned());
    }

    match (backup_dest, restore_source) {
        (Some(_), Some(_)) => {
            Err("cannot combine --backup-db and --restore-db in the same invocation".to_owned())
        }
        (Some(dest_path), None) => {
            if cfg.db_path.as_deref() == Some(Path::new(":memory:")) {
                return Err("cannot use --backup-db with `--db :memory:`".to_owned());
            }
            if cfg.quick_ask || cfg.demo_seed {
                return Err(
                    "cannot combine --backup-db with GUI launch flags (--quick-ask / --demo-seed)"
                        .to_owned(),
                );
            }
            Ok(CliAction::BackupDb {
                db_path: cfg.db_path,
                dest_path,
                existing,
            })
        }
        (None, Some(source_path)) => {
            if cfg.db_path.as_deref() == Some(Path::new(":memory:")) {
                return Err("cannot use --restore-db with `--db :memory:`".to_owned());
            }
            if cfg.quick_ask || cfg.demo_seed {
                return Err(
                    "cannot combine --restore-db with GUI launch flags (--quick-ask / --demo-seed)"
                        .to_owned(),
                );
            }
            Ok(CliAction::RestoreDb {
                db_path: cfg.db_path,
                source_path,
            })
        }
        (None, None) => Ok(CliAction::Run(cfg)),
    }
}

/// Executes a quiescent, integrity-verified SQLite backup (`VACUUM INTO`) for
/// the CLI `--backup-db` command.
///
/// Opens the source database strictly read-only without running migrations,
/// seeding defaults, or touching the OS keychain, and refuses to back up
/// nonexistent, empty, non-SQLite, or unrelated SQLite files without modifying
/// them. An existing file at `dest_path` is only replaced with [`ExistingFile::Replace`].
pub fn execute_backup_db(
    db_path: Option<&Path>,
    dest_path: &Path,
    existing: ExistingFile,
) -> anyhow::Result<BackupReport> {
    let source_db = resolve_db_path(db_path);
    validate_db_path(&source_db).map_err(|msg| anyhow::anyhow!("{msg}"))?;
    if source_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot back up `:memory:` database from CLI");
    }

    let meta = std::fs::symlink_metadata(&source_db).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "source database `{}` does not exist (pass `--db <PATH>` to select a database)",
                source_db.display()
            )
        } else {
            anyhow::anyhow!(
                "cannot inspect source database `{}`: {err}",
                source_db.display()
            )
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        anyhow::bail!(
            "refusing to back up symlink or non-regular database path `{}`",
            source_db.display()
        );
    }

    let report = backup_database_file(&source_db, dest_path, existing).map_err(|err| {
        if let StoreError::Io(io_err) = &err
            && io_err.kind() == std::io::ErrorKind::AlreadyExists
        {
            return anyhow::anyhow!("{err}. Choose another name, or add --overwrite to replace it");
        }
        anyhow::anyhow!(
            "failed to create verified backup from `{}` to `{}`: {err}",
            source_db.display(),
            dest_path.display()
        )
    })?;
    Ok(report)
}

/// Output of a successful `--backup-db`.
#[must_use]
pub fn backup_summary(report: &BackupReport) -> String {
    format!(
        "Backup written to {} ({} bytes, schema v{}).\nIt holds all your chats without encryption, so keep it in a safe place. API keys are not in it.",
        report.destination.display(),
        report.bytes,
        report.schema_version
    )
}

/// Output of a successful `--restore-db`.
#[must_use]
pub fn restore_summary(report: &RestoreReport) -> String {
    let previous = report
        .previous_db_backup
        .as_ref()
        .map_or_else(String::new, |path| {
            format!(
                "\nThe previous database is kept at {}. Delete it when you no longer need it.",
                path.display()
            )
        });
    format!(
        "Restored {} to {} ({} bytes, schema v{}).{previous}",
        report.source_backup.display(),
        report.target_db.display(),
        report.bytes,
        report.schema_version
    )
}

/// Verifies `source_path` and atomically restores it into the resolved database
/// path for the CLI `--restore-db` command. Refuses while Shale uses that database.
pub fn execute_restore_db(
    db_path: Option<&Path>,
    source_path: &Path,
) -> anyhow::Result<RestoreReport> {
    let target_db = resolve_db_path(db_path);
    validate_db_path(&target_db).map_err(|msg| anyhow::anyhow!("{msg}"))?;
    if target_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot restore into `:memory:` database");
    }

    let report = restore_database_from_backup(source_path, &target_db).map_err(|err| {
        anyhow::anyhow!(
            "failed to restore backup `{}` into `{}`: {err}",
            source_path.display(),
            target_db.display()
        )
    })?;
    Ok(report)
}

/// Details recorded when a corrupt SQLite database is quarantined during startup
/// and replaced with a fresh database file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbRecoveryNotice {
    /// Original database path that failed integrity verification.
    pub original_path: PathBuf,
    /// Timestamped quarantine backup path where the corrupt file was moved.
    pub quarantine_path: PathBuf,
    /// Diagnostic reason returned by SQLite / storage verification.
    pub reason: String,
}

impl DbRecoveryNotice {
    /// Formats a user-facing notification message describing the recovery backup.
    #[must_use]
    pub fn notification_message(&self) -> String {
        format!(
            "The database at {} was corrupt or unreadable ({}) and was quarantined to {}. A fresh local database has been initialized.",
            self.original_path.display(),
            self.reason,
            self.quarantine_path.display()
        )
    }
}

/// Result of opening the application SQLite [`Store`] with startup validation
/// and automatic corrupt-database quarantine recovery.
pub struct OpenedStore {
    pub store: Arc<Store>,
    pub recovery_notice: Option<DbRecoveryNotice>,
    /// Set if a restore was waiting for this start.
    pub restore_notice: Option<RestoreNotice>,
}

/// What happened to a database restore that was waiting for this start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreNotice {
    pub level: NotificationLevel,
    pub title: &'static str,
    pub message: String,
    /// The restore still waits, because another program uses the database.
    pub still_pending: bool,
}

impl RestoreNotice {
    fn new(outcome: PendingRestore) -> Option<Self> {
        let (level, title, message, still_pending) = match outcome {
            PendingRestore::None => return None,
            PendingRestore::Finished(report) => (
                NotificationLevel::Success,
                "Backup Restored",
                restore_summary(&report),
                false,
            ),
            PendingRestore::InUse => (
                NotificationLevel::Warning,
                "Restore Is Waiting",
                "Another Shale process uses this database. Quit all of them, then start Shale again to finish the restore.".to_owned(),
                true,
            ),
            PendingRestore::Abandoned { reason } => (
                NotificationLevel::Error,
                "Restore Failed",
                format!("Your chats were not changed. {reason}"),
                false,
            ),
        };
        Some(Self {
            level,
            title,
            message,
            still_pending,
        })
    }
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Moves a corrupt SQLite file (along with any `-wal` and `-shm` sidecars) to a
/// timestamped `.corrupt.<UTC>` quarantine path so no data is silently deleted.
pub fn quarantine_corrupt_db(db_path: &Path) -> std::io::Result<PathBuf> {
    if std::fs::symlink_metadata(db_path)?.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to quarantine a symlink database path",
        ));
    }

    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut candidate = append_path_suffix(db_path, &format!(".corrupt.{stamp}"));
    let mut counter: u32 = 1;
    while candidate.exists() {
        candidate = append_path_suffix(db_path, &format!(".corrupt.{stamp}.{counter}"));
        counter = counter.saturating_add(1);
    }

    std::fs::rename(db_path, &candidate)?;

    for sidecar in ["-wal", "-shm"] {
        let src = append_path_suffix(db_path, sidecar);
        if let Ok(meta) = std::fs::symlink_metadata(&src)
            && !meta.file_type().is_symlink()
        {
            let dst = append_path_suffix(&candidate, sidecar);
            if let Err(err) = std::fs::rename(&src, &dst) {
                tracing::warn!(
                    source = %src.display(),
                    dest = %dst.display(),
                    error = %err,
                    "failed to move corrupt SQLite sidecar during quarantine; removing stale sidecar"
                );
                let _ = std::fs::remove_file(&src);
            }
        }
    }

    Ok(candidate)
}

/// Finishes a waiting restore of the database at `db_path`, then opens it with
/// [`open_validated_store`].
pub fn open_store_with_recovery(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<OpenedStore> {
    validate_db_path(db_path).map_err(|msg| anyhow::anyhow!("{msg}"))?;
    // Must come first: a restore that was stopped can have part of the database set aside.
    let restore = if db_path.as_os_str() == ":memory:" {
        PendingRestore::None
    } else {
        finish_pending_restore(db_path).map_err(|err| {
            anyhow::anyhow!(
                "a restore of the database at `{}` was started but could not be finished: {err}",
                db_path.display()
            )
        })?
    };
    let mut opened = open_validated_store(db_path, secrets)?;
    opened.restore_notice = RestoreNotice::new(restore);
    Ok(opened)
}

/// Opens the SQLite [`Store`] at `db_path` with fast O(1) startup validation and
/// safe recovery:
/// - Rejects invalid/directory paths cleanly with an actionable error.
/// - Checks the 16-byte SQLite file header on regular files before opening.
/// - Does NOT run a synchronous full-DB `PRAGMA quick_check` on startup (that
///   runs throttled in the background after the first frame).
/// - Quarantines corrupt/non-SQLite files only on an invalid SQLite header or
///   genuine SQLite on-disk corruption (`SQLITE_CORRUPT`, `SQLITE_NOTADB`) from
///   `Store::open`, moving `-wal`/`-shm` sidecars to a timestamped backup and
///   opening a fresh database with a [`DbRecoveryNotice`].
/// - Surfaces clear recovery instructions for locked, newer-schema,
///   permission-denied, or non-corruption errors without destroying user data or
///   panicking.
fn open_validated_store(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<OpenedStore> {
    let is_memory = db_path.as_os_str() == ":memory:";

    // Check the 16-byte SQLite file header on regular files before opening SQLite
    // so that an obviously non-SQLite file is quarantined together with its
    // untouched `-wal`/`-shm` sidecars before SQLite can unlink or modify them.
    // Symlinks are intentionally skipped here so `Store::open` enforces symlink rejection.
    let is_regular_file = !is_memory
        && std::fs::symlink_metadata(db_path)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false);
    if is_regular_file {
        const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
        if let Ok(mut file) = std::fs::File::open(db_path) {
            use std::io::Read as _;
            let mut header = [0u8; 16];
            if let Ok(bytes_read) = file.read(&mut header)
                && bytes_read > 0
                && (bytes_read < SQLITE_HEADER.len() || &header != SQLITE_HEADER)
            {
                drop(file);
                let reason = "file is not a valid SQLite 3 database header".to_owned();
                tracing::warn!(
                    path = %db_path.display(),
                    reason = %reason,
                    "non-SQLite database file detected at startup; quarantining with sidecars"
                );
                let quarantine_path = quarantine_corrupt_db(db_path).map_err(|io_err| {
                    anyhow::anyhow!(
                        "database at `{}` is corrupt ({reason}) and could not be quarantined: {io_err}. Move or back up the file manually, or launch with `--db <other-path>`",
                        db_path.display()
                    )
                })?;
                let fresh = Store::open(db_path, secrets).map_err(|fresh_err| {
                    anyhow::anyhow!(
                        "quarantined corrupt database to `{}` but failed to initialize a fresh database at `{}`: {fresh_err}",
                        quarantine_path.display(),
                        db_path.display()
                    )
                })?;
                return Ok(OpenedStore {
                    store: Arc::new(fresh),
                    recovery_notice: Some(DbRecoveryNotice {
                        original_path: db_path.to_path_buf(),
                        quarantine_path,
                        reason,
                    }),
                    restore_notice: None,
                });
            }
        }
    }

    let initial_attempt = Store::open(db_path, Arc::clone(&secrets));

    match initial_attempt {
        Ok(store) => Ok(OpenedStore {
            store: Arc::new(store),
            recovery_notice: None,
            restore_notice: None,
        }),
        Err(err) if is_regular_file && is_corrupt_store_error(&err) => {
            let reason = err.to_string();
            tracing::warn!(
                path = %db_path.display(),
                error = %reason,
                "corrupt SQLite database detected at startup; quarantining and re-initializing"
            );
            let quarantine_path = quarantine_corrupt_db(db_path).map_err(|io_err| {
                anyhow::anyhow!(
                    "database at `{}` is corrupt ({reason}) and could not be quarantined: {io_err}. Move or back up the file manually, or launch with `--db <other-path>`",
                    db_path.display()
                )
            })?;
            let fresh = Store::open(db_path, secrets).map_err(|fresh_err| {
                anyhow::anyhow!(
                    "quarantined corrupt database to `{}` but failed to initialize a fresh database at `{}`: {fresh_err}",
                    quarantine_path.display(),
                    db_path.display()
                )
            })?;
            Ok(OpenedStore {
                store: Arc::new(fresh),
                recovery_notice: Some(DbRecoveryNotice {
                    original_path: db_path.to_path_buf(),
                    quarantine_path,
                    reason,
                }),
                restore_notice: None,
            })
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

    #[test]
    fn parses_backup_and_restore_flags_and_help_text() {
        let help = help_text();
        assert!(help.contains("--backup-db <PATH>"));
        assert!(help.contains("--restore-db <PATH>"));

        assert_eq!(
            parse_args(["--backup-db", "/tmp/shale-backup.db"]),
            Ok(CliAction::BackupDb {
                db_path: None,
                dest_path: PathBuf::from("/tmp/shale-backup.db"),
                existing: ExistingFile::Keep,
            })
        );
        assert_eq!(
            parse_args(["--db", "/tmp/source.db", "--backup-db=/tmp/shale-backup.db"]),
            Ok(CliAction::BackupDb {
                db_path: Some(PathBuf::from("/tmp/source.db")),
                dest_path: PathBuf::from("/tmp/shale-backup.db"),
                existing: ExistingFile::Keep,
            })
        );
        assert_eq!(
            parse_args(["--restore-db", "/tmp/shale-backup.db"]),
            Ok(CliAction::RestoreDb {
                db_path: None,
                source_path: PathBuf::from("/tmp/shale-backup.db"),
            })
        );
        assert_eq!(
            parse_args(["--restore-db=/tmp/shale-backup.db", "--db=/tmp/target.db"]),
            Ok(CliAction::RestoreDb {
                db_path: Some(PathBuf::from("/tmp/target.db")),
                source_path: PathBuf::from("/tmp/shale-backup.db"),
            })
        );
    }

    #[test]
    fn rejects_invalid_backup_and_restore_combinations() {
        assert!(parse_args(["--backup-db"]).is_err());
        assert!(parse_args(["--backup-db="]).is_err());
        assert!(parse_args(["--backup-db", ":memory:"]).is_err());
        assert!(parse_args(["--backup-db", "--quick-ask"]).is_err());
        assert!(parse_args(["--backup-db", "/tmp/dir/"]).is_err());

        assert!(parse_args(["--restore-db"]).is_err());
        assert!(parse_args(["--restore-db="]).is_err());
        assert!(parse_args(["--restore-db", ":memory:"]).is_err());
        assert!(parse_args(["--restore-db", "-h"]).is_err());
        assert!(parse_args(["--restore-db", ".."]).is_err());

        assert!(parse_args(["--overwrite"]).is_err());
        assert!(parse_args(["--restore-db", "/tmp/b.db", "--overwrite"]).is_err());
        assert!(matches!(
            parse_args(["--overwrite", "--backup-db", "/tmp/a.db"]),
            Ok(CliAction::BackupDb {
                existing: ExistingFile::Replace,
                ..
            })
        ));

        // Mutual exclusion and incompatible flags.
        assert!(parse_args(["--backup-db", "/tmp/a.db", "--restore-db", "/tmp/b.db"]).is_err());
        assert!(parse_args(["--db", ":memory:", "--backup-db", "/tmp/a.db"]).is_err());
        assert!(parse_args(["--db", ":memory:", "--restore-db", "/tmp/a.db"]).is_err());
        assert!(parse_args(["--backup-db", "/tmp/a.db", "--quick-ask"]).is_err());
        assert!(parse_args(["--restore-db", "/tmp/a.db", "--demo-seed"]).is_err());
    }

    #[test]
    fn execute_backup_and_restore_roundtrip_and_missing_source_rejection() {
        use shale_store::MemorySecretStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let source_db = dir.path().join("live.db");
        let backup_file = dir.path().join("backup.db");
        let restored_db = dir.path().join("restored.db");

        // Backing up a nonexistent database must fail without creating it.
        assert!(execute_backup_db(Some(&source_db), &backup_file, ExistingFile::Keep).is_err());
        assert!(!source_db.exists());

        // Populate source DB.
        let conv = shale_core::Conversation::new("CLI Backup Roundtrip");
        let msg = shale_core::Message::user(conv.id, None, "cli roundtrip payload");
        {
            let store =
                Store::open(&source_db, Arc::new(MemorySecretStore::new())).expect("open source");
            store.create_conversation(&conv).expect("create conv");
            store.insert_message(&msg).expect("insert msg");
        }

        let backup_report = execute_backup_db(Some(&source_db), &backup_file, ExistingFile::Keep)
            .expect("execute backup");
        assert_eq!(backup_report.destination, backup_file);
        assert!(backup_report.bytes > 0);

        assert!(backup_summary(&backup_report).contains("without encryption"));

        // A second backup to the same name must not replace the first one.
        let first = std::fs::read(&backup_file).expect("read backup");
        let refused = execute_backup_db(Some(&source_db), &backup_file, ExistingFile::Keep)
            .expect_err("existing file must be kept");
        assert!(refused.to_string().contains("--overwrite"), "{refused}");
        assert_eq!(std::fs::read(&backup_file).expect("read backup"), first);
        execute_backup_db(Some(&source_db), &backup_file, ExistingFile::Replace)
            .expect("replace when asked to");

        let restore_report =
            execute_restore_db(Some(&restored_db), &backup_file).expect("execute restore");
        assert_eq!(restore_report.target_db, restored_db);
        assert!(restore_report.previous_db_backup.is_none());

        let reopened =
            Store::open(&restored_db, Arc::new(MemorySecretStore::new())).expect("open restored");
        assert_eq!(
            reopened
                .get_message(msg.id)
                .expect("read restored msg")
                .content,
            "cli roundtrip payload"
        );
    }

    #[test]
    fn execute_backup_db_rejects_empty_and_unrelated_sqlite_without_modifying_source() {
        use shale_store::MemorySecretStore;

        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Existing 0-byte empty file must be rejected without turning it into a Shale DB.
        let empty_file = dir.path().join("empty.db");
        std::fs::write(&empty_file, b"").expect("write empty file");
        let empty_backup = dir.path().join("empty_backup.db");
        assert!(
            execute_backup_db(Some(&empty_file), &empty_backup, ExistingFile::Keep).is_err(),
            "empty file must be rejected by --backup-db"
        );
        assert_eq!(
            std::fs::read(&empty_file).expect("read empty file"),
            b"",
            "empty source file must remain completely unchanged"
        );
        assert!(!empty_backup.exists());

        // 2. Valid unrelated SQLite 3 database (1-page empty schema) must be rejected without
        //    migrating, seeding, or modifying a single byte.
        let mut unrelated_sqlite = vec![0u8; 4096];
        unrelated_sqlite[0..16].copy_from_slice(b"SQLite format 3\0");
        unrelated_sqlite[16..18].copy_from_slice(&4096u16.to_be_bytes());
        unrelated_sqlite[18] = 1;
        unrelated_sqlite[19] = 1;
        unrelated_sqlite[21] = 64;
        unrelated_sqlite[22] = 32;
        unrelated_sqlite[23] = 32;
        unrelated_sqlite[24..28].copy_from_slice(&1u32.to_be_bytes());
        unrelated_sqlite[28..32].copy_from_slice(&1u32.to_be_bytes());
        unrelated_sqlite[44..48].copy_from_slice(&4u32.to_be_bytes());
        unrelated_sqlite[56..60].copy_from_slice(&1u32.to_be_bytes());
        unrelated_sqlite[92..96].copy_from_slice(&1u32.to_be_bytes());
        unrelated_sqlite[96..100].copy_from_slice(&3_046_000u32.to_be_bytes());
        unrelated_sqlite[100] = 0x0d; // empty leaf table B-tree page (sqlite_master)

        let unrelated_db = dir.path().join("unrelated.db");
        std::fs::write(&unrelated_db, &unrelated_sqlite).expect("write unrelated sqlite");
        let unrelated_backup = dir.path().join("unrelated_backup.db");
        assert!(
            execute_backup_db(Some(&unrelated_db), &unrelated_backup, ExistingFile::Keep).is_err(),
            "unrelated SQLite file must be rejected by --backup-db"
        );
        assert_eq!(
            std::fs::read(&unrelated_db).expect("read unrelated db"),
            unrelated_sqlite,
            "unrelated SQLite file must remain byte-for-byte unchanged"
        );
        assert!(!unrelated_backup.exists());

        // 3. Reject `--backup-db` targeting a live SQLite sidecar path (`shale.db-wal` / `-journal`).
        let live_db = dir.path().join("shale.db");
        let store =
            Store::open(&live_db, Arc::new(MemorySecretStore::new())).expect("open live db");
        let conv = shale_core::Conversation::new("CLI Sidecar Protection");
        let msg = shale_core::Message::user(conv.id, None, "live_cli_wal_message");
        store.create_conversation(&conv).expect("create conv");
        store.insert_message(&msg).expect("insert msg");

        let live_wal = append_path_suffix(&live_db, "-wal");
        let live_journal = append_path_suffix(&live_db, "-journal");
        let wal_before = std::fs::read(&live_wal).ok();
        assert!(
            execute_backup_db(Some(&live_db), &live_wal, ExistingFile::Keep).is_err(),
            "--backup-db targeting live -wal sidecar path must be rejected"
        );
        assert_eq!(
            std::fs::read(&live_wal).ok(),
            wal_before,
            "rejected backup to live -wal must not modify live WAL"
        );
        assert!(
            execute_backup_db(Some(&live_db), &live_journal, ExistingFile::Keep).is_err(),
            "--backup-db targeting live -journal sidecar path must be rejected"
        );
        assert!(!live_journal.exists());

        // Valid backup of live WAL-mode DB via CLI helper captures all committed rows.
        let valid_backup = dir.path().join("live_backup.db");
        let report = execute_backup_db(Some(&live_db), &valid_backup, ExistingFile::Keep)
            .expect("live CLI backup");
        assert_eq!(report.destination, valid_backup);
        let reopened = Store::open(&valid_backup, Arc::new(MemorySecretStore::new()))
            .expect("open CLI backup");
        assert_eq!(
            reopened.get_message(msg.id).expect("read msg").content,
            "live_cli_wal_message"
        );
        drop(store);
    }

    #[test]
    fn a_prepared_restore_is_finished_at_the_next_start_305() {
        use shale_store::MemorySecretStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("shale.db");
        let backup = dir.path().join("backup.db");
        let start = || {
            open_store_with_recovery(&db, Arc::new(MemorySecretStore::new())).expect("open store")
        };
        let old = shale_core::Conversation::new("In the backup");
        let new = shale_core::Conversation::new("After the backup");

        let running = start();
        assert_eq!(running.restore_notice, None);
        running.store.create_conversation(&old).expect("chat");
        running.store.backup_to_path(&backup).expect("backup");
        running.store.create_conversation(&new).expect("chat");
        shale_store::prepare_restore(&backup, &db).expect("prepare");

        // The command line refuses, and a second process does not replace the open file.
        let refused = execute_restore_db(Some(&db), &backup).expect_err("in use");
        assert!(refused.to_string().contains("quit Shale"), "{refused}");
        shale_store::prepare_restore(&backup, &db).expect("prepare again");
        let second = start();
        assert!(second.restore_notice.expect("notice").still_pending);
        assert!(second.store.conversation_exists(new.id).expect("read"));
        drop(second.store);
        drop(running);

        let restarted = start();
        let notice = restarted.restore_notice.clone().expect("notice");
        assert_eq!(notice.level, NotificationLevel::Success, "{notice:?}");
        assert!(notice.message.contains(".pre-restore."), "{notice:?}");
        assert!(restarted.store.conversation_exists(old.id).expect("read"));
        assert!(!restarted.store.conversation_exists(new.id).expect("read"));
        drop(restarted);
        assert_eq!(start().restore_notice, None);
    }
}
