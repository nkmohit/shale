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
use shale_store::{Store, StoreError};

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
    /// Opt-in path to write native keystroke/scroll presentation latency capture JSON
    /// (`--bench-latency-out <path>`). When `None` and `SHALE_BENCH_LATENCY_OUT` is unset,
    /// latency instrumentation is completely disabled with zero overhead.
    pub bench_latency_out: Option<PathBuf>,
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
             --db <PATH>                 Use a custom SQLite database file (or :memory:)\n\
             --quick-ask                 Launch the centered 680px Quick-Ask floating window\n\
             --demo-seed                 Seed showcase conversations if the database is empty\n\
             --bench-latency-out <PATH>  Opt-in native keystroke/scroll latency capture JSON\n\
             -h, --help                  Print this help message and exit\n\
             -V, --version               Print version information and exit\n"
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
            unknown => {
                return Err(format!(
                    "unknown argument `{unknown}` (run `shale --help` for usage)"
                ));
            }
        }
    }

    Ok(CliAction::Run(cfg))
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
pub fn open_store_with_recovery(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<OpenedStore> {
    validate_db_path(db_path).map_err(|msg| anyhow::anyhow!("{msg}"))?;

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
                });
            }
        }
    }

    let initial_attempt = Store::open(db_path, Arc::clone(&secrets));

    match initial_attempt {
        Ok(store) => Ok(OpenedStore {
            store: Arc::new(store),
            recovery_notice: None,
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
            }))
        );

        assert_eq!(
            parse_args(["--db=:memory:", "--bench-latency-out=/tmp/cap.json"]),
            Ok(CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from(":memory:")),
                quick_ask: false,
                demo_seed: false,
                bench_latency_out: Some(PathBuf::from("/tmp/cap.json")),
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
        assert!(parse_args(["--bench-latency-out"]).is_err());
        assert!(parse_args(["--bench-latency-out="]).is_err());
        assert!(parse_args(["--bench-latency-out", "   "]).is_err());
        assert!(parse_args(["--bench-latency-out", "--quick-ask"]).is_err());
        assert!(parse_args(["--bench-latency-out", "/tmp/dir/"]).is_err());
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
}
