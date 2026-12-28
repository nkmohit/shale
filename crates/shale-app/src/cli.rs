//! Lightweight zero-dependency command-line argument parser and startup
//! database path validation / recovery helpers for the `shale` binary.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shale_core::{CoreEvent, NotificationLevel, SecretStore, late_keychain_note};
use shale_store::secrets::{
    IntegrityCheckOutcome, SecretBackendStatus, is_corrupt_store_error, is_locked_store_error,
};
use shale_store::{
    AttachmentBlobAuditReport, AttachmentBlobGcReport, BackupReport, CompactionOutcome,
    DefaultDatabase, DefaultDatabaseStatus, ExistingFile, IntegrityCheckCancel,
    ManualCompactionReport, MemorySecretStore, PendingRestore, PreparedDatabase, RestoreReport,
    Store, StoreError, StoreResult, audit_attachment_blobs_readonly_path, backup_database_file,
    checkpoint_store_wal, compact_database_with_space_probe, finish_pending_restore,
    is_restore_prepared, is_windows_network_path, record_former_location_check,
    restore_database_from_backup, validate_existing_shale_database_readonly,
};

pub use crate::recovery::{DamagedDatabaseError, DbRecoveryNotice, StartupNotice};
use crate::recovery::{
    HistoryLoss, StartupLock, StartupLockError, finish_interrupted_recovery,
    pending_recovery_notices, recover_damaged_database, refuse_to_hide_kept_original,
};
use crate::single_instance::InstanceLock;

/// Application version string reported by `--version`.
pub const APP_VERSION: &str = shale_core::APP_VERSION;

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
    /// Opt-in path to write native keystroke/scroll presentation latency capture JSON
    /// (`--bench-latency-out <path>`). When `None` and `SHALE_BENCH_LATENCY_OUT` is unset,
    /// latency instrumentation is completely disabled with zero overhead.
    pub bench_latency_out: Option<PathBuf>,
    /// Positional `shale://` URLs, `file://` URLs, or local `.json`/`.md`/`.markdown`/`.jsonl`
    /// document paths passed on the command line for safe routing or import confirmation.
    pub open_targets: Vec<String>,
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
    AuditAttachments {
        /// Optional `--db` override; `None` resolves to [`default_db_path`].
        db_path: Option<PathBuf>,
    },
    GcAttachments {
        /// Optional `--db` override; `None` resolves to [`default_db_path`].
        db_path: Option<PathBuf>,
    },
    CompactDb {
        /// Optional `--db` override; `None` resolves to [`default_db_path`].
        db_path: Option<PathBuf>,
    },
    PrintHelp,
    PrintVersion,
}

/// Returns the default OS database path (`<data_local_dir>/shale/shale.db`), matching
/// [`shale_store::db::default_db_path`] consistently across Linux, macOS, and
/// Windows (`%LOCALAPPDATA%\shale\shale.db`, or `%APPDATA%\shale\shale.db` for a
/// profile whose local files Windows can delete at sign-out).
#[must_use]
pub fn default_db_path() -> Option<PathBuf> {
    shale_store::db::default_db_path()
}

/// Resolves the database to open at startup, first moving one left at the other
/// Windows default location (normally `%APPDATA%\shale\shale.db`).
///
/// Unlike [`CliConfig::resolved_db_path`] this touches the disk. A `--db` path
/// is returned as given and never triggers a move. Keep the result until the
/// database is open.
///
/// # Errors
///
/// Fails instead of returning the path of a new database that could hide an
/// existing one. See [`database_location_error_message`].
pub fn prepare_startup_database(config: &CliConfig) -> StoreResult<PreparedDatabase> {
    if config.db_path.is_none()
        && let Some(prepared) = shale_store::prepare_default_database()?
    {
        return Ok(prepared);
    }
    Ok(PreparedDatabase::unchecked(config.resolved_db_path()))
}

/// Explains why [`prepare_startup_database`] refused to choose a database.
#[must_use]
pub fn database_location_error_message(err: &StoreError) -> String {
    match err {
        StoreError::DatabaseUnreachable { location, reason } => format!(
            "Shale cannot tell whether your chats are at {location} ({reason}).\n\nNo new database was created, so nothing is hidden or lost. If this folder is on a server, connect to your network or VPN and try again.\n\nIf the folder is gone for good, start Shale with `--db <path>` to choose another database file."
        ),
        StoreError::DatabaseMoveInProgress { target } => format!(
            "Another Shale is still moving or opening the database at {}. Wait until its window appears, then try again.",
            target.display()
        ),
        other => format!("cannot choose a database: {other}"),
    }
}

/// A message about the database location shown when the first window opens. It
/// stays until the user dismisses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseLocationNotice {
    /// Set for a lasting condition, which is shown at every start until the user
    /// has dismissed it once (see [`acknowledge_startup_notice`]).
    pub acknowledge_id: Option<String>,
    pub level: NotificationLevel,
    pub title: &'static str,
    pub message: String,
}

/// Prefix of the settings that record dismissed startup notices.
const ACKNOWLEDGED_NOTICE_SETTING_PREFIX: &str = "startup.acknowledged_notice.";

/// Builds the startup notices for where the database was found, and records in
/// `store` that the old location was examined.
#[must_use]
pub fn database_location_notices(
    store: &Store,
    database: &DefaultDatabase,
) -> Vec<DatabaseLocationNotice> {
    if let Err(err) = record_former_location_check(store, &database.status) {
        tracing::warn!(error = %err, "could not record the check of the old database location");
    }
    // The network check follows Windows path rules, where `//a/b` is a share.
    let on_network = cfg!(windows) && is_windows_network_path(&database.path);
    build_database_location_notices(store, database, on_network)
}

fn build_database_location_notices(
    store: &Store,
    database: &DefaultDatabase,
    on_network: bool,
) -> Vec<DatabaseLocationNotice> {
    let path = database.path.display();
    let mut notices = Vec::new();
    match &database.status {
        DefaultDatabaseStatus::NotChecked | DefaultDatabaseStatus::Current => {}
        DefaultDatabaseStatus::Moved {
            from,
            kept_copy,
            set_aside,
        } => {
            let mut message = format!("Your database was moved from {} to {path}.", from.display());
            if let Some(kept_copy) = kept_copy {
                message.push_str(&format!(
                    " The original is still at {}. Shale does not update it. You can delete it once you no longer need it.",
                    kept_copy.display()
                ));
            }
            if let Some(set_aside) = set_aside {
                message.push_str(&format!(
                    " A database without chats was in its place and is now at {}.",
                    set_aside.display()
                ));
            }
            notices.push(DatabaseLocationNotice {
                acknowledge_id: None,
                level: NotificationLevel::Info,
                title: "Database Moved",
                message,
            });
        }
        DefaultDatabaseStatus::Restored { from } => notices.push(DatabaseLocationNotice {
            acknowledge_id: None,
            level: NotificationLevel::Warning,
            title: "Older Chats Restored",
            message: format!(
                "There was no database at {path}, so Shale copied an earlier one from {}. Newer chats may be on another computer. If you see this again on this computer, its local files are being deleted: start Shale with `--db <path>` and a folder that is kept.",
                from.display()
            ),
        }),
        DefaultDatabaseStatus::LegacyKept { legacy } => notices.push(DatabaseLocationNotice {
            acknowledge_id: Some(format!("legacy-database:{}", legacy.display())),
            level: NotificationLevel::Warning,
            title: "Older Database Found",
            message: format!(
                "Shale is using {path}. A different database also exists at {} and was not changed. To see its chats, launch with `--db` and that path.",
                legacy.display()
            ),
        }),
        DefaultDatabaseStatus::LegacyUnreachable { location, reason } => {
            notices.push(DatabaseLocationNotice {
                acknowledge_id: Some(format!("unreachable-database:{location}")),
                level: NotificationLevel::Warning,
                title: "Older Database Not Checked",
                message: format!(
                    "Shale is using {path}. It could not check whether older chats are at {location} ({reason}). If chats are missing, connect to your network or VPN and restart Shale."
                ),
            });
        }
        DefaultDatabaseStatus::MoveFailed { reason } => notices.push(DatabaseLocationNotice {
            acknowledge_id: None,
            level: NotificationLevel::Warning,
            title: "Database Not Moved",
            message: format!(
                "Shale could not move your database to its new default folder ({reason}) and is still using {path}. Close other Shale windows and restart to try again."
            ),
        }),
    }
    if on_network {
        tracing::warn!(path = %path, "database is on a network share, where SQLite WAL mode is unsafe");
        notices.push(DatabaseLocationNotice {
            acknowledge_id: Some(format!("network-database:{path}")),
            level: NotificationLevel::Warning,
            title: "Database on a Network Share",
            message: format!(
                "{path} is on a network share, where SQLite can fail or corrupt data. Never open it on two computers at once. To avoid the share, launch with `--db <path>` on a local drive whose files are kept when you sign out."
            ),
        });
    }
    notices.retain(|notice| {
        let Some(id) = &notice.acknowledge_id else {
            return true;
        };
        match store.get_setting(&format!("{ACKNOWLEDGED_NOTICE_SETTING_PREFIX}{id}")) {
            Ok(acknowledged) => acknowledged.is_none(),
            Err(err) => {
                tracing::warn!(id, error = %err, "could not read notice state");
                true
            }
        }
    });
    notices
}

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
             shale [OPTIONS] [URL | FILE]...\n\
         \n\
         OPTIONS:\n\
             --db <PATH>          Use a custom SQLite database file (or :memory:)\n\
             --backup-db <PATH>   Write a checked copy of the database to a new file and exit.\n\
                                  It holds all chats unencrypted, but no API keys\n\
             --overwrite          Let --backup-db replace an existing file\n\
             --restore-db <PATH>  Replace the database with a backup and exit. Quit Shale first.\n\
                                  The previous database is kept next to it\n\
             --audit-attachments  Audit attachment blobs and reference links read-only and exit\n\
             --gc-attachments     Rebuild attachment blob links and delete unreferenced blobs.\n\
                                  Non-destructive; quit Shale first\n\
             --compact-db         Explicitly compact the database (including legacy DBs over\n\
                                  256 MiB) with free-space check and exit. Quit Shale first\n\
             --quick-ask          Launch the centered 680px Quick-Ask floating window\n\
             \x20                    (activates Quick Ask if Shale is already running)\n\
             --demo-seed          Seed showcase conversations if the database is empty\n\
             --bench-latency-out <PATH>\n\
                                  Opt-in native keystroke/scroll latency capture JSON\n\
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

/// Validates a raw `--bench-latency-out` file path argument.
pub fn validate_bench_output_path_arg(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("empty path provided to --bench-latency-out".to_owned());
    }
    if raw.trim().is_empty() {
        return Err("whitespace-only path provided to --bench-latency-out".to_owned());
    }
    if raw.contains('\0') {
        return Err("invalid path provided to --bench-latency-out: contains NUL byte".to_owned());
    }
    if raw.starts_with('-') {
        return Err(format!(
            "invalid path `{raw}` provided to --bench-latency-out: looks like a CLI flag (prefix relative filenames with `./`)"
        ));
    }
    if raw == "." || raw == ".." || raw.ends_with('/') || raw.ends_with('\\') {
        return Err(format!(
            "invalid path `{raw}` provided to --bench-latency-out: expected a JSON file path, not a directory"
        ));
    }
    let path = PathBuf::from(raw);
    if path.is_dir() {
        return Err(format!(
            "invalid path `{}` provided to --bench-latency-out: existing directory",
            path.display()
        ));
    }
    Ok(path)
}

/// A validated CLI positional target ready to forward over IPC or open locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedOpenTarget {
    Url(String),
    File(String),
}

/// Resolves relative CLI file arguments against `cwd` and re-validates every target.
pub fn resolve_cli_open_targets_from(
    targets: &[String],
    cwd: &Path,
) -> Result<Vec<ResolvedOpenTarget>, String> {
    let mut resolved = Vec::with_capacity(targets.len());
    for raw in targets {
        if shale_core::is_url_like_arg(raw) {
            match shale_core::parse_open_url(raw).map_err(|err| err.to_string())? {
                shale_core::OpenTarget::Url(_) => {
                    resolved.push(ResolvedOpenTarget::Url(raw.clone()))
                }
                shale_core::OpenTarget::File(path) => {
                    resolved.push(ResolvedOpenTarget::File(path));
                }
            }
            continue;
        }
        shale_core::validate_cli_file_path(raw).map_err(|err| err.to_string())?;
        let candidate = Path::new(raw);
        let abs = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            let mut joined = cwd.to_path_buf();
            for comp in candidate.components() {
                match comp {
                    std::path::Component::CurDir => {}
                    std::path::Component::Normal(part) => joined.push(part),
                    _ => return Err("invalid relative file path".to_owned()),
                }
            }
            joined
        };
        let abs_str = abs
            .to_str()
            .ok_or_else(|| "file path must be valid UTF-8".to_owned())?;
        let validated =
            shale_core::validate_open_file_path(abs_str).map_err(|err| err.to_string())?;
        resolved.push(ResolvedOpenTarget::File(validated));
    }
    Ok(resolved)
}

/// Resolves relative CLI file arguments against the current working directory.
pub fn resolve_cli_open_targets(targets: &[String]) -> Result<Vec<ResolvedOpenTarget>, String> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let cwd = std::env::current_dir()
        .map_err(|err| format!("cannot determine current working directory: {err}"))?;
    resolve_cli_open_targets_from(targets, &cwd)
}

fn validate_positional_open_target(raw: &str) -> Result<String, String> {
    if shale_core::is_url_like_arg(raw) {
        shale_core::parse_open_url(raw).map_err(|err| err.to_string())?;
        Ok(raw.to_owned())
    } else {
        shale_core::validate_cli_file_path(raw).map_err(|err| err.to_string())?;
        Ok(raw.to_owned())
    }
}

/// Parses command-line arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    enum DbCommand {
        Backup(PathBuf),
        Restore(PathBuf),
        AuditAttachments,
        GcAttachments,
        CompactDb,
    }

    impl DbCommand {
        const fn flag(&self) -> &'static str {
            match self {
                Self::Backup(_) => "--backup-db",
                Self::Restore(_) => "--restore-db",
                Self::AuditAttachments => "--audit-attachments",
                Self::GcAttachments => "--gc-attachments",
                Self::CompactDb => "--compact-db",
            }
        }
    }

    let mut cfg = CliConfig::default();
    let mut db_command: Option<DbCommand> = None;
    let mut existing = ExistingFile::Keep;
    let mut positional_only = false;
    let mut iter = args.into_iter();

    let set_db_command = |slot: &mut Option<DbCommand>, next: DbCommand| -> Result<(), String> {
        if let Some(prev) = slot.as_ref()
            && prev.flag() != next.flag()
        {
            return Err(format!(
                "cannot combine {} and {} in the same invocation",
                prev.flag(),
                next.flag()
            ));
        }
        *slot = Some(next);
        Ok(())
    };

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        if positional_only {
            if cfg.open_targets.len() >= shale_core::MAX_OPEN_TARGETS_PER_LAUNCH {
                return Err(format!(
                    "too many URL or file arguments (maximum {})",
                    shale_core::MAX_OPEN_TARGETS_PER_LAUNCH
                ));
            }
            cfg.open_targets.push(validate_positional_open_target(arg)?);
            continue;
        }
        match arg {
            "--" => positional_only = true,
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
                set_db_command(&mut db_command, DbCommand::Backup(validated))?;
            }
            other if other.starts_with("--backup-db=") => {
                let path = &other["--backup-db=".len()..];
                let validated = validate_path_arg("--backup-db", path, false)?;
                set_db_command(&mut db_command, DbCommand::Backup(validated))?;
            }
            "--restore-db" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path value after --restore-db".to_owned())?;
                let validated = validate_path_arg("--restore-db", value.as_ref(), false)?;
                set_db_command(&mut db_command, DbCommand::Restore(validated))?;
            }
            other if other.starts_with("--restore-db=") => {
                let path = &other["--restore-db=".len()..];
                let validated = validate_path_arg("--restore-db", path, false)?;
                set_db_command(&mut db_command, DbCommand::Restore(validated))?;
            }
            "--audit-attachments" => {
                set_db_command(&mut db_command, DbCommand::AuditAttachments)?;
            }
            "--gc-attachments" => {
                set_db_command(&mut db_command, DbCommand::GcAttachments)?;
            }
            "--compact-db" => {
                set_db_command(&mut db_command, DbCommand::CompactDb)?;
            }
            "--bench-latency-out" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path value after --bench-latency-out".to_owned())?;
                let validated = validate_bench_output_path_arg(value.as_ref())?;
                cfg.bench_latency_out = Some(validated);
            }
            other if other.starts_with("--bench-latency-out=") => {
                let path = &other["--bench-latency-out=".len()..];
                let validated = validate_bench_output_path_arg(path)?;
                cfg.bench_latency_out = Some(validated);
            }
            flag if flag.starts_with('-') => {
                return Err(format!(
                    "unknown argument `{flag}` (run `shale --help` for usage)"
                ));
            }
            target => {
                if cfg.open_targets.len() >= shale_core::MAX_OPEN_TARGETS_PER_LAUNCH {
                    return Err(format!(
                        "too many URL or file arguments (maximum {})",
                        shale_core::MAX_OPEN_TARGETS_PER_LAUNCH
                    ));
                }
                cfg.open_targets
                    .push(validate_positional_open_target(target)?);
            }
        }
    }

    if existing == ExistingFile::Replace && !matches!(db_command, Some(DbCommand::Backup(_))) {
        return Err("--overwrite can only be used with --backup-db".to_owned());
    }

    match db_command {
        Some(cmd) => {
            let flag = cmd.flag();
            if cfg.db_path.as_deref() == Some(Path::new(":memory:")) {
                return Err(format!("cannot use {flag} with `--db :memory:`"));
            }
            if cfg.quick_ask
                || cfg.demo_seed
                || cfg.bench_latency_out.is_some()
                || !cfg.open_targets.is_empty()
            {
                return Err(format!(
                    "cannot combine {flag} with GUI launch flags or URL/file arguments"
                ));
            }
            match cmd {
                DbCommand::Backup(dest_path) => Ok(CliAction::BackupDb {
                    db_path: cfg.db_path,
                    dest_path,
                    existing,
                }),
                DbCommand::Restore(source_path) => Ok(CliAction::RestoreDb {
                    db_path: cfg.db_path,
                    source_path,
                }),
                DbCommand::AuditAttachments => Ok(CliAction::AuditAttachments {
                    db_path: cfg.db_path,
                }),
                DbCommand::GcAttachments => Ok(CliAction::GcAttachments {
                    db_path: cfg.db_path,
                }),
                DbCommand::CompactDb => Ok(CliAction::CompactDb {
                    db_path: cfg.db_path,
                }),
            }
        }
        None => {
            if cfg.quick_ask && !cfg.open_targets.is_empty() {
                return Err(
                    "cannot combine --quick-ask with URL or file arguments (use `shale://quick-ask`)"
                        .to_owned(),
                );
            }
            Ok(CliAction::Run(cfg))
        }
    }
}

/// Finds the database for a command that runs without a window.
///
/// `prepare` is [`prepare_startup_database`] outside of tests. Commands must use the
/// same function as the app: on Windows the chats can still be at the old default
/// location, where [`CliConfig::resolved_db_path`] does not look. Keep the result
/// until the command is done.
fn prepare_command_database(
    db_path: Option<&Path>,
    prepare: impl FnOnce(&CliConfig) -> StoreResult<PreparedDatabase>,
) -> anyhow::Result<PreparedDatabase> {
    let config = CliConfig {
        db_path: db_path.map(Path::to_path_buf),
        ..CliConfig::default()
    };
    let prepared =
        prepare(&config).map_err(|err| anyhow::anyhow!(database_location_error_message(&err)))?;
    validate_db_path(&prepared.database.path).map_err(|msg| anyhow::anyhow!("{msg}"))?;
    Ok(prepared)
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
    let prepared = prepare_command_database(db_path, prepare_startup_database)?;
    backup_prepared_database(&prepared, dest_path, existing)
}

fn backup_prepared_database(
    prepared: &PreparedDatabase,
    dest_path: &Path,
    existing: ExistingFile,
) -> anyhow::Result<BackupReport> {
    let source_db = &prepared.database.path;
    if source_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot back up `:memory:` database from CLI");
    }
    // An interrupted recovery can have the newest chats set aside, so finish it first.
    let lock = lock_database_files(source_db, STARTUP_LOCK_TIMEOUT)?;
    finish_interrupted_recovery(source_db, &lock)?;

    let meta = std::fs::symlink_metadata(source_db).map_err(|err| {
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

    let report = backup_database_file(source_db, dest_path, existing).map_err(|err| {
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
    let prepared = prepare_command_database(db_path, prepare_startup_database)?;
    restore_prepared_database(&prepared, source_path)
}

fn restore_prepared_database(
    prepared: &PreparedDatabase,
    source_path: &Path,
) -> anyhow::Result<RestoreReport> {
    let target_db = &prepared.database.path;
    if target_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot restore into `:memory:` database");
    }
    let _instance = match InstanceLock::try_acquire(target_db) {
        Ok(None) => anyhow::bail!("Shale is using `{}`; quit Shale first", target_db.display()),
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(error = %err, "cannot lock the database for the restore");
            None
        }
    };
    let lock = lock_database_files(target_db, STARTUP_LOCK_TIMEOUT)?;
    finish_interrupted_recovery(target_db, &lock)?;

    let report = restore_database_from_backup(source_path, target_db).map_err(|err| {
        anyhow::anyhow!(
            "failed to restore backup `{}` into `{}`: {err}",
            source_path.display(),
            target_db.display()
        )
    })?;
    Ok(report)
}

fn ensure_existing_regular_database(db_path: &Path, action: &str) -> anyhow::Result<()> {
    let meta = std::fs::symlink_metadata(db_path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "database `{}` does not exist (pass `--db <PATH>` to select a database)",
                db_path.display()
            )
        } else {
            anyhow::anyhow!("cannot inspect database `{}`: {err}", db_path.display())
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        anyhow::bail!(
            "refusing to {action} symlink or non-regular database path `{}`",
            db_path.display()
        );
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = append_path_suffix(db_path, suffix);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(sidecar_meta)
                if sidecar_meta.file_type().is_symlink() || !sidecar_meta.file_type().is_file() =>
            {
                anyhow::bail!(
                    "refusing to {action} database `{}` with symlink or non-regular SQLite sidecar `{}`",
                    db_path.display(),
                    sidecar.display()
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                anyhow::bail!(
                    "cannot inspect SQLite sidecar `{}`: {err}",
                    sidecar.display()
                );
            }
        }
    }
    Ok(())
}

/// Runs a non-destructive read-only attachment-blob consistency audit for the CLI
/// `--audit-attachments` command without running migrations or full salvage.
pub fn execute_audit_attachments(
    db_path: Option<&Path>,
) -> anyhow::Result<AttachmentBlobAuditReport> {
    let prepared = prepare_command_database(db_path, prepare_startup_database)?;
    let source_db = &prepared.database.path;
    if source_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot audit `:memory:` database from CLI");
    }
    let lock = lock_database_files(source_db, STARTUP_LOCK_TIMEOUT)?;
    finish_interrupted_recovery(source_db, &lock)?;
    ensure_existing_regular_database(source_db, "audit")?;

    audit_attachment_blobs_readonly_path(source_db).map_err(|err| {
        anyhow::anyhow!(
            "failed to audit attachment blobs in `{}`: {err}",
            source_db.display()
        )
    })
}

/// Output of a successful `--audit-attachments`.
#[must_use]
pub fn audit_attachments_summary(report: &AttachmentBlobAuditReport) -> String {
    let status = if report.is_consistent() {
        "consistent"
    } else if report.has_repairable_issues() {
        "repairable issues found (run `shale --gc-attachments` to repair links and remove unreferenced blobs)"
    } else {
        "non-repairable metadata issues detected"
    };
    format!(
        "Attachment blob audit ({status}):\n\
         - Blobs: {} ({} bytes)\n\
         - Links: {}\n\
         - Missing links: {}\n\
         - Stale links: {}\n\
         - Unreferenced blobs: {} ({} bytes)\n\
         - Dangling blob_sha256 refs: {} (across {} messages)\n\
         - Unreadable message attachment rows: {}",
        report.total_blobs,
        report.total_blob_bytes,
        report.total_links,
        report.missing_links,
        report.stale_links,
        report.unreferenced_blobs,
        report.unreferenced_blob_bytes,
        report.dangling_blob_refs,
        report.messages_with_dangling_refs,
        report.unreadable_messages,
    )
}

/// Runs non-destructive attachment-blob link repair and orphan GC for the CLI
/// `--gc-attachments` command without running full salvage. Refuses while Shale
/// uses that database.
pub fn execute_gc_attachments(db_path: Option<&Path>) -> anyhow::Result<AttachmentBlobGcReport> {
    let prepared = prepare_command_database(db_path, prepare_startup_database)?;
    let target_db = &prepared.database.path;
    if target_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot run attachment blob GC on `:memory:` database");
    }
    let _instance = match InstanceLock::try_acquire(target_db) {
        Ok(None) => anyhow::bail!("Shale is using `{}`; quit Shale first", target_db.display()),
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(error = %err, "cannot lock the database for attachment GC");
            None
        }
    };
    let lock = lock_database_files(target_db, STARTUP_LOCK_TIMEOUT)?;
    finish_interrupted_recovery(target_db, &lock)?;
    ensure_existing_regular_database(target_db, "run attachment GC on")?;
    validate_existing_shale_database_readonly(target_db).map_err(|err| {
        anyhow::anyhow!(
            "refusing to run attachment GC on `{}`: {err}",
            target_db.display()
        )
    })?;

    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(target_db, secrets)
        .map_err(|err| anyhow::anyhow!("cannot open database `{}`: {err}", target_db.display()))?;
    let report = store.gc_attachment_blobs().map_err(|err| {
        anyhow::anyhow!(
            "failed to run attachment blob GC on `{}`: {err}",
            target_db.display()
        )
    })?;
    let _ = checkpoint_store_wal(&store);
    Ok(report)
}

/// Output of a successful `--gc-attachments`.
#[must_use]
pub fn gc_attachments_summary(report: &AttachmentBlobGcReport) -> String {
    let mut summary = format!(
        "Attachment blob GC complete:\n\
         - Links rebuilt: {}\n\
         - Stale links removed: {}\n\
         - Orphaned blobs deleted: {} ({} bytes reclaimed)",
        report.links_rebuilt,
        report.stale_links_removed,
        report.orphaned_blobs_deleted,
        report.reclaimed_bytes,
    );
    if report.audit.dangling_blob_refs > 0 {
        summary.push_str(&format!(
            "\n- Dangling blob_sha256 refs left untouched: {} (across {} messages)",
            report.audit.dangling_blob_refs, report.audit.messages_with_dangling_refs
        ));
    }
    if report.audit.unreadable_messages > 0 {
        summary.push_str(&format!(
            "\n- Unreadable message attachment rows preserved: {}",
            report.audit.unreadable_messages
        ));
    }
    summary
}

/// Explicitly compacts the database (including legacy non-`auto_vacuum` databases
/// larger than 256 MiB) for the CLI `--compact-db` command with free-space check
/// and cooperative cancellation. Refuses while Shale uses that database.
pub fn execute_compact_db(
    db_path: Option<&Path>,
    cancel: &IntegrityCheckCancel,
) -> anyhow::Result<ManualCompactionReport> {
    execute_compact_db_with_runner(db_path, |store| {
        shale_store::compact_database(store, cancel)
    })
}

/// Like [`execute_compact_db`], using a custom free-space probe for deterministic testing.
pub fn execute_compact_db_with_space_probe<F>(
    db_path: Option<&Path>,
    cancel: &IntegrityCheckCancel,
    available_space: F,
) -> anyhow::Result<ManualCompactionReport>
where
    F: Fn(&Path) -> std::io::Result<u64>,
{
    execute_compact_db_with_runner(db_path, |store| {
        compact_database_with_space_probe(store, cancel, &available_space)
    })
}

fn execute_compact_db_with_runner(
    db_path: Option<&Path>,
    run: impl FnOnce(&Store) -> StoreResult<ManualCompactionReport>,
) -> anyhow::Result<ManualCompactionReport> {
    let prepared = prepare_command_database(db_path, prepare_startup_database)?;
    let target_db = &prepared.database.path;
    if target_db.as_os_str() == ":memory:" {
        anyhow::bail!("cannot compact `:memory:` database from CLI");
    }
    let _instance = match InstanceLock::try_acquire(target_db) {
        Ok(None) => anyhow::bail!("Shale is using `{}`; quit Shale first", target_db.display()),
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(error = %err, "cannot lock the database for compaction");
            None
        }
    };
    let lock = lock_database_files(target_db, STARTUP_LOCK_TIMEOUT)?;
    finish_interrupted_recovery(target_db, &lock)?;
    ensure_existing_regular_database(target_db, "compact")?;
    validate_existing_shale_database_readonly(target_db)
        .map_err(|err| anyhow::anyhow!("refusing to compact `{}`: {err}", target_db.display()))?;

    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(target_db, secrets)
        .map_err(|err| anyhow::anyhow!("cannot open database `{}`: {err}", target_db.display()))?;
    let report = run(&store).map_err(|err| {
        anyhow::anyhow!(
            "failed to compact database `{}`: {err}",
            target_db.display()
        )
    })?;

    match report.outcome {
        CompactionOutcome::Completed | CompactionOutcome::NotNeeded => Ok(report),
        CompactionOutcome::InsufficientSpace => {
            if let Some(req) = &report.insufficient_space {
                match req.available_bytes {
                    Some(avail) => anyhow::bail!(
                        "insufficient free disk space in `{}` to compact `{}` (requires {} bytes, {} bytes available)",
                        req.directory.display(),
                        target_db.display(),
                        req.required_bytes,
                        avail
                    ),
                    None => anyhow::bail!(
                        "cannot determine free disk space in `{}` to compact `{}` (requires {} bytes)",
                        req.directory.display(),
                        target_db.display(),
                        req.required_bytes
                    ),
                }
            }
            anyhow::bail!(
                "insufficient free disk space to compact `{}`",
                target_db.display()
            );
        }
        CompactionOutcome::Interrupted => {
            anyhow::bail!(
                "compaction of `{}` was cancelled; the database was left unchanged",
                target_db.display()
            );
        }
        CompactionOutcome::TooLarge => {
            anyhow::bail!(
                "database `{}` exceeded compaction limit",
                target_db.display()
            );
        }
    }
}

/// Output of a successful `--compact-db`.
#[must_use]
pub fn compact_db_summary(report: &ManualCompactionReport) -> String {
    match report.outcome {
        CompactionOutcome::Completed => format!(
            "Compacted database ({} bytes -> {} bytes, incremental auto-vacuum enabled, WAL {}).",
            report.file_bytes_before,
            report.file_bytes_after,
            if report.wal_truncated {
                "truncated"
            } else {
                "pending checkpoint"
            }
        ),
        CompactionOutcome::NotNeeded => format!(
            "Database already uses incremental auto-vacuum ({} bytes -> {} bytes, {} free pages reclaimed).",
            report.file_bytes_before, report.file_bytes_after, report.released_pages
        ),
        _ => format!("Compaction ended with outcome {:?}.", report.outcome),
    }
}

/// Result of opening the application SQLite [`Store`] with startup validation
/// and recovery of damaged databases.
pub struct OpenedStore {
    pub store: Arc<Store>,
    /// Set when this start recovered the database.
    pub recovery_notice: Option<DbRecoveryNotice>,
    /// What the user has to be told, from this start or an earlier one.
    pub notices: Vec<StartupNotice>,
    /// Set if a restore was waiting for this start.
    pub restore_notice: Option<RestoreNotice>,
}

impl OpenedStore {
    fn new(store: Store, recovery_notice: Option<DbRecoveryNotice>) -> Self {
        Self {
            notices: pending_recovery_notices(&store),
            store: Arc::new(store),
            recovery_notice,
            restore_notice: None,
        }
    }
}

/// How long a start waits for another one that is opening or recovering the same
/// database. No window is visible yet, so a longer wait would look like a hang.
const STARTUP_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Takes the lock for looking at and moving the database files. The inner error means
/// that locking does not work there. Fails if another process keeps the lock.
fn lock_database_files(
    db_path: &Path,
    timeout: Duration,
) -> anyhow::Result<Result<StartupLock, io::Error>> {
    match StartupLock::acquire(db_path, timeout) {
        Ok(lock) => Ok(Ok(lock)),
        Err(StartupLockError::Busy) => anyhow::bail!(
            "Another Shale is opening or recovering the database at `{}`. Recovering a large database can take minutes. Wait until its window appears, then try again, or launch with `--db <other-path>`",
            db_path.display()
        ),
        // A healthy database still opens, but no file is moved without the lock.
        Err(StartupLockError::Unavailable(err)) => {
            tracing::debug!(error = %err, "cannot lock the database for startup");
            Ok(Err(err))
        }
    }
}

pub(crate) fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Explains the risk when other users may be able to write to the folder of the
/// open database at `db_path`, or returns `None` when there is nothing to report.
///
/// The `0600` mode of the database stops others from reading it, but anyone who
/// can write to its folder can still delete or replace it. Only the mode bits are
/// checked, so write access granted by an access control list is not noticed.
#[must_use]
pub fn shared_folder_warning(db_path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        if db_path.as_os_str() == ":memory:" {
            return None;
        }
        let folder = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let folder_meta = std::fs::metadata(folder).ok()?;
        // Shale created or tightened this file, so its owner is the current user.
        let user_id = std::fs::symlink_metadata(db_path).ok()?.uid();
        others_can_replace_files(
            folder_meta.mode(),
            folder_meta.uid(),
            folder_meta.gid(),
            user_id,
        )
        .then(|| {
            format!(
                "Other users of this computer may be able to write to the folder {}. They could delete or replace your Shale database there. Use a folder that only you can write to, or remove their write access.",
                folder.display()
            )
        })
    }
    #[cfg(not(unix))]
    {
        let _ = db_path;
        None
    }
}

/// Whether a folder's mode bits let someone other than `user_id` delete or
/// replace files in it.
#[cfg(unix)]
fn others_can_replace_files(mode: u32, owner_id: u32, group_id: u32, user_id: u32) -> bool {
    // In a sticky folder such as /tmp, users can only remove their own files.
    if mode & 0o1000 != 0 {
        return false;
    }
    // Many Linux systems give each user a private group with the user's own
    // number and create folders as 0775, which shares them with nobody.
    let is_private_group = cfg!(target_os = "linux") && owner_id == user_id && group_id == user_id;
    mode & 0o002 != 0 || (mode & 0o020 != 0 && !is_private_group)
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
    let lock = lock_database_files(db_path, lock_timeout)?;
    finish_interrupted_recovery(db_path, &lock)?;
    // Only after that: undoing an interrupted recovery could otherwise put the old `-wal` next
    // to the restored database.
    let restore = finish_pending_restore(db_path).map_err(|err| {
        let path = db_path.display();
        if is_restore_prepared(db_path) {
            anyhow::anyhow!(
                "a restore of the database at `{path}` was started but could not be finished: {err}"
            )
        } else {
            // Nothing says that there is a restore; the folder itself cannot be read.
            anyhow::anyhow!("cannot open database at `{path}`: {err}")
        }
    })?;
    let restore_notice = RestoreNotice::new(restore);
    let opened = open_locked_store(db_path, secrets, history_loss, &lock);
    match (opened, restore_notice) {
        (Ok(opened), restore_notice) => Ok(OpenedStore {
            restore_notice,
            ..opened
        }),
        // The question window finds this error by its type, so it must stay as it is.
        (Err(err), Some(notice)) if err.is::<DamagedDatabaseError>() => {
            tracing::warn!(title = notice.title, "{}", notice.message);
            Err(err)
        }
        // Nothing else would tell where a finished restore put the previous database.
        (Err(err), Some(notice)) => Err(anyhow::anyhow!(
            "{err}\n\n{}: {}",
            notice.title,
            notice.message
        )),
        (Err(err), None) => Err(err),
    }
}

/// Opens the database once interrupted recoveries and restores are finished.
fn open_locked_store(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
    history_loss: HistoryLoss,
    lock: &Result<StartupLock, io::Error>,
) -> anyhow::Result<OpenedStore> {
    if history_loss == HistoryLoss::AskFirst {
        refuse_to_hide_kept_original(db_path)?;
    }
    open_database_files(db_path, secrets, history_loss, lock)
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
/// volatile in-memory secret store so removing an API key never falsely claims
/// that a key in the keychain is gone. The engine itself reports whether a saved
/// key is held for this session only.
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
            level,
            title,
            message,
        } if title == "API Key Removed" => CoreEvent::Notification {
            level,
            title: "API Key Removed (Session Only)".to_owned(),
            message: format!(
                "{message} OS keychain is unavailable: a key saved there earlier cannot be deleted now and may be used again after a restart. {}",
                late_keychain_note!()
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

/// Environment variable read by `shale` to opt into native-window keystroke-to-present
/// and 10k-message scroll frame-presentation instrumentation and specify the output JSON path.
pub const BENCH_LATENCY_OUT_ENV: &str = "SHALE_BENCH_LATENCY_OUT";

/// Optional JSON configuration string overriding [`shale_ui::NativeLatencyBenchConfig`]
/// when [`BENCH_LATENCY_OUT_ENV`] or `--bench-latency-out` is enabled.
pub const BENCH_LATENCY_CONFIG_ENV: &str = "SHALE_BENCH_LATENCY_CONFIG";

/// Resolves the opt-in native latency capture output path from CLI flags or environment.
///
/// Explicit `--bench-latency-out` takes precedence over `SHALE_BENCH_LATENCY_OUT`.
/// Returns `None` when both are unset or blank so normal launches incur zero overhead.
#[must_use]
pub fn resolve_bench_latency_out(
    cli_path: Option<&Path>,
    env_value: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(path) = cli_path {
        return Some(path.to_path_buf());
    }
    let value = env_value?;
    if value.is_empty() {
        return None;
    }
    if let Some(text) = value.to_str()
        && text.trim().is_empty()
    {
        return None;
    }
    Some(PathBuf::from(value))
}

/// Parses an optional JSON override string from [`BENCH_LATENCY_CONFIG_ENV`] into a
/// sanitized [`shale_ui::NativeLatencyBenchConfig`].
pub fn parse_bench_latency_config(
    raw: Option<&str>,
) -> Result<shale_ui::NativeLatencyBenchConfig, String> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(shale_ui::NativeLatencyBenchConfig::default());
    };
    serde_json::from_str::<shale_ui::NativeLatencyBenchConfig>(text)
        .map(shale_ui::NativeLatencyBenchConfig::sanitized)
        .map_err(|err| format!("invalid {BENCH_LATENCY_CONFIG_ENV} JSON: {err}"))
}

/// Atomically writes a [`shale_ui::NativeLatencyCapture`] payload as pretty-printed JSON,
/// creating missing parent directories if needed.
pub fn write_bench_latency_capture(
    path: &Path,
    capture: &shale_ui::NativeLatencyCapture,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut payload = serde_json::to_vec_pretty(capture)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    payload.push(b'\n');

    let tmp = append_path_suffix(path, &format!(".tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &payload).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, &payload)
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
            parse_args([
                "--db",
                "/tmp/test.db",
                "--quick-ask",
                "--demo-seed",
                "--bench-latency-out",
                "/tmp/latency.json",
            ]),
            Ok(CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from("/tmp/test.db")),
                quick_ask: true,
                demo_seed: true,
                bench_latency_out: Some(PathBuf::from("/tmp/latency.json")),
                open_targets: Vec::new(),
            }))
        );

        assert_eq!(
            parse_args(["--db=:memory:", "--bench-latency-out=/tmp/cap.json"]),
            Ok(CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from(":memory:")),
                quick_ask: false,
                demo_seed: false,
                bench_latency_out: Some(PathBuf::from("/tmp/cap.json")),
                open_targets: Vec::new(),
            }))
        );
    }

    #[test]
    fn parses_positional_urls_and_files_and_resolves_relative_paths() {
        let parsed = parse_args([
            "--db",
            "/tmp/test.db",
            "shale://settings/mcp",
            "file:///tmp/export.md",
            "./conversations.json",
            "--",
            "-dashed.json",
        ])
        .expect("valid positional args");
        let CliAction::Run(cfg) = parsed else {
            panic!("expected Run");
        };
        assert_eq!(
            cfg.open_targets,
            vec![
                "shale://settings/mcp",
                "file:///tmp/export.md",
                "./conversations.json",
                "-dashed.json",
            ]
        );

        let resolved = resolve_cli_open_targets_from(&cfg.open_targets, Path::new("/work"))
            .expect("resolve relative targets");
        assert_eq!(
            resolved,
            vec![
                ResolvedOpenTarget::Url("shale://settings/mcp".to_owned()),
                ResolvedOpenTarget::File("/tmp/export.md".to_owned()),
                ResolvedOpenTarget::File(
                    Path::new("/work")
                        .join("conversations.json")
                        .to_string_lossy()
                        .into_owned()
                ),
                ResolvedOpenTarget::File(
                    Path::new("/work")
                        .join("-dashed.json")
                        .to_string_lossy()
                        .into_owned()
                ),
            ]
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
        assert!(parse_args(["--bench-latency-out"]).is_err());
        assert!(parse_args(["--bench-latency-out="]).is_err());
        assert!(parse_args(["--bench-latency-out", "   "]).is_err());
        assert!(parse_args(["--bench-latency-out", "--quick-ask"]).is_err());
        assert!(parse_args(["--bench-latency-out", "/tmp/dir/"]).is_err());
        assert!(parse_args(["--unknown-flag"]).is_err());
        assert!(parse_args(["http://evil.example/payload"]).is_err());
        assert!(parse_args(["shale://unknown"]).is_err());
        assert!(parse_args(["../escape.json"]).is_err());
        assert!(parse_args(["/tmp/script.sh"]).is_err());
        assert!(parse_args(["--quick-ask", "shale://open"]).is_err());
        assert!(parse_args(["--backup-db", "/tmp/b.db", "/tmp/chat.json"]).is_err());
        assert!(parse_args(["--restore-db", "/tmp/b.db", "shale://open"]).is_err());
        let too_many: Vec<String> = (0..=shale_core::MAX_OPEN_TARGETS_PER_LAUNCH)
            .map(|i| format!("/tmp/export-{i}.json"))
            .collect();
        assert!(parse_args(too_many).is_err());
    }

    #[test]
    fn default_db_path_matches_store_crate() {
        assert_eq!(default_db_path(), shale_store::db::default_db_path());
    }

    #[cfg(unix)]
    #[test]
    fn shared_folder_warning_covers_group_write_except_private_groups() {
        const USER: u32 = 1000;
        const TEAM: u32 = 2000;
        assert!(others_can_replace_files(0o775, USER, TEAM, USER));
        assert!(others_can_replace_files(0o2775, TEAM, TEAM, USER));
        assert!(!others_can_replace_files(0o755, USER, TEAM, USER));
        assert!(!others_can_replace_files(0o1777, 0, 0, USER));
        // The private group convention only exists on Linux.
        assert_eq!(
            others_can_replace_files(0o775, USER, USER, USER),
            !cfg!(target_os = "linux")
        );
        assert!(others_can_replace_files(0o777, USER, USER, USER));
    }

    #[test]
    fn explicit_db_path_is_never_relocated() {
        let config = CliConfig {
            db_path: Some(PathBuf::from("custom.db")),
            ..CliConfig::default()
        };
        assert_eq!(
            prepare_startup_database(&config).unwrap().database,
            DefaultDatabase {
                path: PathBuf::from("custom.db"),
                status: DefaultDatabaseStatus::NotChecked,
            }
        );
    }

    #[test]
    fn lasting_location_notices_return_until_they_are_dismissed() {
        let secrets = Arc::new(shale_store::MemorySecretStore::new());
        let store = Store::open_in_memory(secrets).expect("open store");
        let notices = |status: DefaultDatabaseStatus, on_network| {
            let database = DefaultDatabase {
                path: PathBuf::from("new.db"),
                status,
            };
            build_database_location_notices(&store, &database, on_network)
        };
        let titles = |notices: &[DatabaseLocationNotice]| {
            notices
                .iter()
                .map(|notice| notice.title)
                .collect::<Vec<_>>()
        };
        let dismiss = |notices: &[DatabaseLocationNotice]| {
            for id in notices.iter().filter_map(|n| n.acknowledge_id.as_deref()) {
                acknowledge_startup_notice(&store, id).unwrap();
            }
        };
        let kept = |name: &str| DefaultDatabaseStatus::LegacyKept {
            legacy: PathBuf::from(name),
        };
        let failed = || DefaultDatabaseStatus::MoveFailed {
            reason: "busy".to_owned(),
        };

        assert!(notices(DefaultDatabaseStatus::Current, false).is_empty());
        let moved = DefaultDatabaseStatus::Moved {
            from: PathBuf::from("old.db"),
            kept_copy: Some(PathBuf::from("old.db.before-move")),
            set_aside: Some(PathBuf::from("new.db.set-aside.1")),
        };
        let shown = notices(moved, false);
        assert_eq!(titles(&shown), ["Database Moved"]);
        for file in ["old.db.before-move", "new.db.set-aside.1"] {
            assert!(shown[0].message.contains(file), "{}", shown[0].message);
        }

        // Closing the app without dismissing the notice does not hide it.
        for _ in 0..2 {
            assert_eq!(
                titles(&notices(kept("a.db"), false)),
                ["Older Database Found"]
            );
        }
        dismiss(&notices(kept("a.db"), false));
        assert!(notices(kept("a.db"), false).is_empty());
        assert_eq!(
            titles(&notices(kept("b.db"), false)),
            ["Older Database Found"]
        );

        // A failed move is actionable, so it is repeated until it succeeds.
        let shown = notices(failed(), true);
        assert_eq!(
            titles(&shown),
            ["Database Not Moved", "Database on a Network Share"]
        );
        dismiss(&shown);
        assert_eq!(titles(&notices(failed(), true)), ["Database Not Moved"]);
    }

    #[test]
    fn refused_start_names_the_folder_and_a_way_out() {
        let message = database_location_error_message(&StoreError::DatabaseUnreachable {
            location: r"\\server\home\shale\shale.db".to_owned(),
            reason: "network path not found".to_owned(),
        });
        for part in [r"\\server\home", "network path not found", "--db"] {
            assert!(message.contains(part), "{message}");
        }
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

        // The command line refuses and leaves the prepared restore alone, and a second
        // process does not replace the open file.
        let refused = execute_restore_db(Some(&db), &backup).expect_err("in use");
        assert!(refused.to_string().contains("quit Shale"), "{refused}");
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

    /// Windows keeps the chats at the old default location until the first start after
    /// an update, or longer if they cannot be moved.
    #[test]
    fn backup_and_restore_find_a_database_at_the_former_location_305() {
        use shale_store::{MemorySecretStore, db::FormerLocation, relocate::prepare_database_at};

        let open = |path: &Path| {
            Store::open(path, Arc::new(MemorySecretStore::new())).expect("open store")
        };
        let dir = tempfile::tempdir().expect("tempdir");
        for base in ["Roaming", "Local"] {
            std::fs::create_dir(dir.path().join(base)).expect("base folder");
        }
        let former = dir.path().join("Roaming").join("shale").join("shale.db");
        let current = dir.path().join("Local").join("shale").join("shale.db");
        let prepare = || {
            prepare_command_database(None, |config| {
                assert_eq!(config.db_path, None);
                prepare_database_at(&current, &FormerLocation::At(former.clone()))
            })
            .expect("prepare")
        };

        let chat = shale_core::Conversation::new("Before the update");
        let message = shale_core::Message::user(chat.id, None, "hello");
        let running = open(&former);
        running.create_conversation(&chat).expect("chat");
        running.insert_message(&message).expect("message");

        // A running Shale keeps the database where it is.
        let first = dir.path().join("first.db");
        backup_prepared_database(&prepare(), &first, ExistingFile::Keep).expect("backup");
        assert!(open(&first).conversation_exists(chat.id).expect("read"));
        restore_prepared_database(&prepare(), &first).expect_err("in use");
        assert!(!current.exists(), "a second database would hide the chats");
        drop(running);

        // Otherwise the command moves it first, so nothing is left behind.
        let second = dir.path().join("second.db");
        backup_prepared_database(&prepare(), &second, ExistingFile::Keep).expect("backup");
        assert!(open(&second).conversation_exists(chat.id).expect("read"));
        let report = restore_prepared_database(&prepare(), &second).expect("restore");
        assert_eq!(report.target_db, current);
        let previous = report.previous_db_backup.expect("previous database");
        assert!(open(&previous).conversation_exists(chat.id).expect("read"));
        assert!(!former.exists());
    }

    #[test]
    fn a_failed_start_still_reports_the_restore_305() {
        use shale_store::MemorySecretStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("shale.db");
        let backup = dir.path().join("backup.db");
        let secrets = || Arc::new(MemorySecretStore::new());
        let store = Store::open_in_memory(secrets()).expect("open store");
        store.backup_to_path(&backup).expect("backup");
        // A copy has no `-wal`, so its name is free.
        std::fs::copy(&backup, &db).expect("database");
        shale_store::prepare_restore(&backup, &db).expect("prepare");

        // A folder in place of the `-wal` stops both the restore and SQLite.
        std::fs::create_dir(append_path_suffix(&db, "-wal")).expect("folder");
        let Err(err) = open_store_with_recovery(&db, secrets()) else {
            panic!("the database must not open");
        };
        assert!(err.to_string().contains("Restore Failed"), "{err}");
    }

    #[test]
    fn resolve_and_parse_bench_latency_options_preserve_zero_overhead_default() {
        assert_eq!(resolve_bench_latency_out(None, None), None);
        assert_eq!(resolve_bench_latency_out(None, Some(OsString::new())), None);
        assert_eq!(
            resolve_bench_latency_out(None, Some(OsString::from("  \t\n"))),
            None
        );
        assert_eq!(
            resolve_bench_latency_out(None, Some(OsString::from("/tmp/env_cap.json"))),
            Some(PathBuf::from("/tmp/env_cap.json"))
        );
        assert_eq!(
            resolve_bench_latency_out(
                Some(Path::new("/tmp/cli_cap.json")),
                Some(OsString::from("/tmp/env_cap.json"))
            ),
            Some(PathBuf::from("/tmp/cli_cap.json"))
        );

        assert_eq!(
            parse_bench_latency_config(None).expect("default config"),
            shale_ui::NativeLatencyBenchConfig::default()
        );
        assert_eq!(
            parse_bench_latency_config(Some("  ")).expect("blank config"),
            shale_ui::NativeLatencyBenchConfig::default()
        );
        let parsed = parse_bench_latency_config(Some(
            r#"{"keystroke_samples": 12, "discrete_scroll_steps": 15, "continuous_scroll_frames": 40, "min_messages": 10000}"#,
        ))
        .expect("custom JSON config");
        assert_eq!(parsed.keystroke_samples, 12);
        assert_eq!(parsed.discrete_scroll_steps, 15);
        assert_eq!(parsed.continuous_scroll_frames, 40);
        assert_eq!(parsed.min_messages, 10_000);
        assert!(parse_bench_latency_config(Some("{invalid-json")).is_err());
    }

    #[test]
    fn write_bench_latency_capture_writes_atomic_valid_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("nested").join("native_capture.json");
        let capture = shale_ui::NativeLatencyCapture {
            schema_version: shale_ui::NATIVE_LATENCY_SCHEMA_VERSION,
            captured_at_utc: "2026-01-02T03:04:05Z".to_owned(),
            clock_domain: "std::time::Instant".to_owned(),
            present_boundary_method: shale_ui::PRESENT_BOUNDARY_METHOD.to_owned(),
            platform: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            build_profile: "debug".to_owned(),
            message_count: 10_000,
            viewport_width_px: 1440.0,
            viewport_height_px: 900.0,
            display_refresh_interval_ms: Some(8.333),
            display_refresh_hz: Some(120.0),
            system_frame_limits: Vec::new(),
            keystroke_dispatch_mode: "window_dispatch_keystroke".to_owned(),
            scroll_dispatch_mode: "window_scroll_event".to_owned(),
            config: shale_ui::NativeLatencyBenchConfig::default(),
            expected_typed_text: "shale".to_owned(),
            observed_typed_text: "shale".to_owned(),
            characters_in_order: true,
            keystroke_samples: Vec::new(),
            discrete_scroll_samples: Vec::new(),
            continuous_scroll: shale_ui::ContinuousScrollCapture {
                frames_driven: 0,
                frame_intervals_ms: Vec::new(),
                frame_cpu_ms: Vec::new(),
                stall_threshold_ms: 12.0,
                dropped_frame_threshold_ms: 12.5,
                stalls_over_threshold: 0,
                estimated_dropped_frames: 0,
                scroll_position_changes: 0,
                active_stalls: Vec::new(),
            },
        };

        write_bench_latency_capture(&out_path, &capture).expect("write capture json");
        let raw = std::fs::read_to_string(&out_path).expect("read capture json");
        let decoded: shale_ui::NativeLatencyCapture =
            serde_json::from_str(&raw).expect("parse capture json");
        assert_eq!(decoded, capture);
    }

    #[test]
    fn parses_attachment_audit_gc_and_compact_cli_flags_and_rejects_invalid_combinations() {
        let help = help_text();
        assert!(help.contains("--audit-attachments"));
        assert!(help.contains("--gc-attachments"));
        assert!(help.contains("--compact-db"));

        assert_eq!(
            parse_args(["--audit-attachments"]),
            Ok(CliAction::AuditAttachments { db_path: None })
        );
        assert_eq!(
            parse_args(["--db", "/tmp/shale.db", "--audit-attachments"]),
            Ok(CliAction::AuditAttachments {
                db_path: Some(PathBuf::from("/tmp/shale.db"))
            })
        );
        assert_eq!(
            parse_args(["--gc-attachments", "--db=/tmp/shale.db"]),
            Ok(CliAction::GcAttachments {
                db_path: Some(PathBuf::from("/tmp/shale.db"))
            })
        );
        assert_eq!(
            parse_args(["--compact-db", "--db", "/tmp/shale.db"]),
            Ok(CliAction::CompactDb {
                db_path: Some(PathBuf::from("/tmp/shale.db"))
            })
        );

        // Reject invalid combinations.
        assert!(parse_args(["--audit-attachments", "--gc-attachments"]).is_err());
        assert!(parse_args(["--gc-attachments", "--compact-db"]).is_err());
        assert!(parse_args(["--compact-db", "--backup-db", "/tmp/b.db"]).is_err());
        assert!(parse_args(["--audit-attachments", "--db", ":memory:"]).is_err());
        assert!(parse_args(["--gc-attachments", "--db", ":memory:"]).is_err());
        assert!(parse_args(["--compact-db", "--db", ":memory:"]).is_err());
        assert!(parse_args(["--audit-attachments", "--quick-ask"]).is_err());
        assert!(parse_args(["--gc-attachments", "--demo-seed"]).is_err());
        assert!(parse_args(["--compact-db", "--overwrite"]).is_err());
        assert!(parse_args(["--compact-db", "shale://open"]).is_err());
    }

    #[test]
    fn cli_audit_and_gc_attachments_and_manual_compact_work_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy_cli.db");

        // Create a legacy database without auto_vacuum, then upgrade through Store::open.
        rusqlite::Connection::open(&db_path)
            .and_then(|conn| conn.execute_batch("CREATE TABLE legacy_placeholder (id INTEGER);"))
            .expect("create legacy db");
        {
            let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).expect("open");
            let conv = shale_core::Conversation::new("CLI Maintenance");
            store.create_conversation(&conv).expect("create conv");
            let mut msg = shale_core::Message::user(conv.id, None, "attached");
            msg.attachments.push(shale_core::Attachment {
                id: shale_core::AttachmentId::new(),
                name: "live.png".into(),
                mime_type: "image/png".into(),
                kind: shale_core::AttachmentKind::Image,
                size_bytes: 12,
                path: None,
                data_base64: Some(shale_core::encode_base64(b"LIVE-BYTES-1")),
                blob_sha256: None,
            });
            store.insert_message(&msg).expect("insert msg");
            checkpoint_store_wal(&store).expect("checkpoint");
        }

        // Plant a missing link and an unreferenced orphan blob.
        let orphan_sha = "a".repeat(64);
        {
            let conn = rusqlite::Connection::open(&db_path).expect("raw open");
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
                false,
            )
            .expect("disable triggers");
            conn.execute_batch("DELETE FROM message_attachment_blobs;")
                .expect("drop links");
            conn.execute(
                "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
                 VALUES (?1, 'image/png', 11, X'4F525048414E424C4F4221')",
                rusqlite::params![orphan_sha],
            )
            .expect("insert orphan");
        }

        // 1. Read-only audit reports issues without modifying the DB.
        let audit = execute_audit_attachments(Some(&db_path)).expect("cli audit");
        assert_eq!(audit.missing_links, 1);
        assert_eq!(audit.unreferenced_blobs, 1);
        assert!(audit_attachments_summary(&audit).contains("repairable issues found"));

        // 2. Non-destructive GC repairs links and removes the orphan blob.
        let gc = execute_gc_attachments(Some(&db_path)).expect("cli gc");
        assert_eq!(gc.links_rebuilt, 1);
        assert_eq!(gc.orphaned_blobs_deleted, 1);
        assert!(gc_attachments_summary(&gc).contains("Orphaned blobs deleted: 1"));

        let post_audit = execute_audit_attachments(Some(&db_path)).expect("post audit");
        assert!(post_audit.is_consistent());

        // 3. Manual compact rejects low disk space and cancelled handle cleanly.
        let low_space_err = execute_compact_db_with_space_probe(
            Some(&db_path),
            &IntegrityCheckCancel::new(),
            |_| Ok(1024),
        )
        .expect_err("low space must fail");
        assert!(
            low_space_err
                .to_string()
                .contains("insufficient free disk space"),
            "{low_space_err}"
        );

        let cancelled = IntegrityCheckCancel::new();
        cancelled.cancel();
        let cancelled_err =
            execute_compact_db_with_space_probe(Some(&db_path), &cancelled, |_| Ok(u64::MAX))
                .expect_err("cancelled compact must fail");
        assert!(
            cancelled_err.to_string().contains("cancelled"),
            "{cancelled_err}"
        );

        // 4. Manual compact refuses while another Shale instance holds InstanceLock.
        let held = InstanceLock::try_acquire(&db_path)
            .expect("acquire lock")
            .expect("lock free");
        let busy_err = execute_compact_db_with_space_probe(
            Some(&db_path),
            &IntegrityCheckCancel::new(),
            |_| Ok(u64::MAX),
        )
        .expect_err("busy instance must fail");
        assert!(
            busy_err.to_string().contains("quit Shale first"),
            "{busy_err}"
        );
        drop(held);

        // 5. Manual compact succeeds and switches legacy DB to incremental auto_vacuum.
        let compacted = execute_compact_db_with_space_probe(
            Some(&db_path),
            &IntegrityCheckCancel::new(),
            |_| Ok(u64::MAX),
        )
        .expect("cli compact");
        assert_eq!(compacted.outcome, CompactionOutcome::Completed);
        assert!(compact_db_summary(&compacted).contains("incremental auto-vacuum enabled"));

        let mode: i64 = rusqlite::Connection::open(&db_path)
            .expect("reopen")
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .expect("pragma");
        assert_eq!(mode, 2);

        // 6. Missing database path fails cleanly without creating a new file.
        let missing = dir.path().join("does_not_exist.db");
        assert!(execute_audit_attachments(Some(&missing)).is_err());
        assert!(execute_gc_attachments(Some(&missing)).is_err());
        assert!(execute_compact_db(Some(&missing), &IntegrityCheckCancel::new()).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn cli_maintenance_commands_refuse_foreign_files_and_symlinked_sidecars_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");

        let empty_file = dir.path().join("empty.db");
        std::fs::write(&empty_file, b"").expect("create empty file");

        let text_file = dir.path().join("notes.txt");
        let text_contents = b"not a sqlite database\nkeep intact\n";
        std::fs::write(&text_file, text_contents).expect("create text file");

        let foreign_db = dir.path().join("foreign.db");
        {
            let conn = rusqlite::Connection::open(&foreign_db).expect("create foreign sqlite");
            conn.execute_batch("CREATE TABLE notes(x TEXT); INSERT INTO notes VALUES ('keep');")
                .expect("populate foreign sqlite");
        }
        let foreign_bytes_before = std::fs::read(&foreign_db).expect("read foreign db");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for path in [&empty_file, &text_file, &foreign_db] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
                    .expect("set 0644 mode");
            }
        }

        // Empty file, plain text file, and unrelated SQLite DB must all be rejected cleanly
        // by --audit-attachments, --gc-attachments, and --compact-db with zero mutations.
        for path in [&empty_file, &text_file, &foreign_db] {
            assert!(
                execute_audit_attachments(Some(path)).is_err(),
                "--audit-attachments must reject {}",
                path.display()
            );
            assert!(
                execute_gc_attachments(Some(path)).is_err(),
                "--gc-attachments must reject {}",
                path.display()
            );
            assert!(
                execute_compact_db_with_space_probe(
                    Some(path),
                    &IntegrityCheckCancel::new(),
                    |_| Ok(u64::MAX),
                )
                .is_err(),
                "--compact-db must reject {}",
                path.display()
            );
        }

        assert!(std::fs::read(&empty_file).expect("read empty").is_empty());
        assert_eq!(std::fs::read(&text_file).expect("read text"), text_contents);
        assert_eq!(
            std::fs::read(&foreign_db).expect("read foreign"),
            foreign_bytes_before
        );
        {
            let conn = rusqlite::Connection::open(&foreign_db).expect("reopen foreign");
            let tables: Vec<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("collect");
            assert_eq!(
                tables,
                vec!["notes".to_owned()],
                "foreign SQLite DB must not be migrated or seeded with Shale tables"
            );
        }
        for path in [&empty_file, &text_file, &foreign_db] {
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(
                    std::fs::symlink_metadata(append_path_suffix(path, suffix)).is_err(),
                    "must not create {suffix} sidecar for {}",
                    path.display()
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::symlink_metadata(path)
                    .expect("stat")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode,
                    0o644,
                    "permissions of {} must remain unchanged (no chmod 0600)",
                    path.display()
                );
            }
        }

        // Unix symlinked DB path and symlinked -wal / -shm sidecars must be rejected by all three.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let valid_db = dir.path().join("valid.db");
            {
                let store = Store::open(&valid_db, Arc::new(MemorySecretStore::new()))
                    .expect("open valid shale db");
                checkpoint_store_wal(&store).expect("checkpoint");
            }
            let db_symlink = dir.path().join("valid_link.db");
            symlink(&valid_db, &db_symlink).expect("create db symlink");
            assert!(execute_audit_attachments(Some(&db_symlink)).is_err());
            assert!(execute_gc_attachments(Some(&db_symlink)).is_err());
            assert!(
                execute_compact_db_with_space_probe(
                    Some(&db_symlink),
                    &IntegrityCheckCancel::new(),
                    |_| Ok(u64::MAX),
                )
                .is_err()
            );

            let victim = dir.path().join("sidecar_victim.txt");
            std::fs::write(&victim, b"victim bytes").expect("write victim");
            let dangling = dir.path().join("missing_target");
            for suffix in ["-wal", "-shm"] {
                let sidecar = append_path_suffix(&valid_db, suffix);
                let _ = std::fs::remove_file(&sidecar);
                for target in [&victim, &dangling] {
                    symlink(target, &sidecar).expect("create sidecar symlink");
                    assert!(
                        execute_audit_attachments(Some(&valid_db)).is_err(),
                        "--audit-attachments must reject symlinked {suffix}"
                    );
                    assert!(
                        execute_gc_attachments(Some(&valid_db)).is_err(),
                        "--gc-attachments must reject symlinked {suffix}"
                    );
                    assert!(
                        execute_compact_db_with_space_probe(
                            Some(&valid_db),
                            &IntegrityCheckCancel::new(),
                            |_| Ok(u64::MAX),
                        )
                        .is_err(),
                        "--compact-db must reject symlinked {suffix}"
                    );
                    std::fs::remove_file(&sidecar).expect("remove sidecar symlink");
                }
            }
            assert_eq!(
                std::fs::read(&victim).expect("read victim"),
                b"victim bytes"
            );
        }
    }
}
