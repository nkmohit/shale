//! Default database location and the one-time move away from the old one.
//!
//! Shale used to keep its database in the platform's *roaming* data directory.
//! On Windows that is `%APPDATA%`, which folder redirection can place on a
//! network share, where SQLite's WAL mode is unsafe. The database now lives in
//! the *local* data directory (`%LOCALAPPDATA%`). The two directories are
//! identical on macOS and Linux, so nothing moves there.
//!
//! Windows can delete the local directory at sign-out when the user has a
//! roaming, mandatory or temporary profile. For those profiles the default stays
//! in `%APPDATA%`, and a database found in the local directory moves back (see
//! [`crate::db::default_db_path`]). "Old location" below means whichever of the
//! two directories is not the default.
//!
//! Three rules protect the data:
//!
//! - **Shale never deletes a database.** The old file is either renamed to the
//!   new place, or copied and then kept as `shale.db.before-move`. A chatless
//!   database in the way is renamed aside.
//! - **"Cannot tell" is not "not there".** The old database counts as absent only
//!   if its folder could be listed. Otherwise a database that has chats is
//!   opened with a notice, and if there is none, startup fails with
//!   [`StoreError::DatabaseUnreachable`] instead of creating an empty one.
//! - **One process at a time.** [`PreparedDatabase`] holds a lock until the caller
//!   has opened the database, so that a second start cannot move the file between
//!   the decision and the open.
//!
//! The move itself:
//!
//! 1. The old database is opened with an exclusive lock, its WAL is folded into
//!    the main file, and it is switched to a rollback journal, so no `-wal` or
//!    `-shm` sidecar remains. This fails if another process has it open.
//! 2. The remaining single file is renamed, which is atomic within a volume.
//! 3. Across volumes, it is copied to a staging file, synced, compared byte for
//!    byte, renamed into place, and only then is the old file renamed.
//!
//! Everything here takes explicit paths, so the logic runs on every platform.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

use crate::Store;
use crate::db::{FormerLocation, default_database_locations, sidecar_path};
use crate::db::{SQLITE_SIDECAR_SUFFIXES, ensure_private_dir, reject_symlink_or_non_file};
use crate::error::{StoreError, StoreResult};

/// How long to wait for another process to release a database.
const DATABASE_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a second start waits while another one moves or opens the database.
const MOVE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Suffix of the lock file beside the new database. The file is never deleted,
/// because two processes could then lock two different files of one name.
const MOVE_LOCK_SUFFIX: &str = ".move-lock";

/// Suffix of the partial file written while copying across volumes.
const STAGING_SUFFIX: &str = ".relocating";

/// Suffix of the file that names the renames of a database recovery while they are
/// under way (`recovery/exchange.rs` in `shale-app`).
const RECOVERY_MARKER_SUFFIX: &str = ".recovery-pending";

/// Suffix of an old database that was copied and then kept.
const KEPT_COPY_SUFFIX: &str = ".before-move";

/// Setting recording that the old location was examined at least once since this
/// database came into use. From then on an unreachable old location is normal,
/// for example a laptop away from the file server.
const FORMER_LOCATION_CHECKED_KEY: &str = "storage.former_location_checked";

/// Tables whose rows are the user's own work, as opposed to seeded defaults and
/// the empty conversation of a first start.
const USER_CONTENT_TABLES: [&str; 3] = ["messages", "arena_sessions", "knowledge_folders"];

/// What happened to a database at the old default location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultDatabaseStatus {
    /// The path was given explicitly, or the platform has only one default
    /// location, so no other place was examined.
    NotChecked,
    /// The old location was examined and there was nothing to move.
    Current,
    /// The old database was moved from `from` to the new location.
    Moved {
        from: PathBuf,
        /// The untouched original, if the move had to copy it.
        kept_copy: Option<PathBuf>,
        /// Where a database without chats that was in the way is now.
        set_aside: Option<PathBuf>,
    },
    /// There was no database, although an earlier move had left a copy of one.
    /// That copy was copied back and still exists.
    Restored { from: PathBuf },
    /// Both locations hold different data. The new location is used and the old
    /// database is left untouched.
    LegacyKept { legacy: PathBuf },
    /// The new location is used, but it is unknown whether the old one, never
    /// examined so far, holds a database too.
    LegacyUnreachable { location: String, reason: String },
    /// The move did not happen, so the old database is used in place. The next
    /// launch tries again.
    MoveFailed { reason: String },
}

/// The database file to open by default, and how it was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultDatabase {
    pub path: PathBuf,
    pub status: DefaultDatabaseStatus,
}

/// A chosen database that no other starting Shale can move away.
///
/// Keep this value until the database is open. An open database cannot be moved.
#[derive(Debug)]
#[must_use = "dropping this lets another process move the database before it is opened"]
pub struct PreparedDatabase {
    pub database: DefaultDatabase,
    _move_lock: Option<File>,
}

impl PreparedDatabase {
    /// Wraps a path that is used as given.
    pub fn unchecked(path: PathBuf) -> Self {
        Self {
            database: DefaultDatabase {
                path,
                status: DefaultDatabaseStatus::NotChecked,
            },
            _move_lock: None,
        }
    }
}

/// Moves a database left at the old default location, then returns the one to
/// open. Returns `None` when the platform exposes no per-user data directory.
///
/// Performs blocking file I/O and must run before the database is opened.
///
/// # Errors
///
/// Fails when a new database would have to be created although it is unknown
/// whether an old one exists, and when another process keeps the move lock.
pub fn prepare_default_database() -> StoreResult<Option<PreparedDatabase>> {
    let Some((target, former)) = default_database_locations()? else {
        return Ok(None);
    };
    prepare_database_at(&target, &former).map(Some)
}

/// [`prepare_default_database`] for explicit locations.
///
/// # Errors
///
/// See [`prepare_default_database`].
pub fn prepare_database_at(
    target: &Path,
    former: &FormerLocation,
) -> StoreResult<PreparedDatabase> {
    prepare_with(target, former, MOVE_LOCK_TIMEOUT, |from, to| {
        std::fs::rename(from, to)
    })
}

/// Records that the old location was examined, once `store` is the database that
/// [`prepare_default_database`] chose.
///
/// # Errors
///
/// Fails when the setting cannot be written.
pub fn record_former_location_check(
    store: &Store,
    status: &DefaultDatabaseStatus,
) -> StoreResult<()> {
    match status {
        DefaultDatabaseStatus::Current
        | DefaultDatabaseStatus::Moved { .. }
        | DefaultDatabaseStatus::Restored { .. }
        | DefaultDatabaseStatus::LegacyKept { .. } => {
            if store.get_setting(FORMER_LOCATION_CHECKED_KEY)?.is_none() {
                store.set_setting(FORMER_LOCATION_CHECKED_KEY, "1")?;
            }
            Ok(())
        }
        DefaultDatabaseStatus::NotChecked
        | DefaultDatabaseStatus::LegacyUnreachable { .. }
        | DefaultDatabaseStatus::MoveFailed { .. } => Ok(()),
    }
}

fn prepare_with(
    target: &Path,
    former: &FormerLocation,
    lock_timeout: Duration,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> StoreResult<PreparedDatabase> {
    let legacy = match former {
        FormerLocation::None => {
            return Ok(PreparedDatabase::unchecked(target.to_path_buf()));
        }
        FormerLocation::At(legacy) => Ok(legacy.as_path()),
        FormerLocation::Unresolved { location } => Err(location.as_str()),
    };

    // Before anything creates folders: a folder made here would look like proof
    // that the real one was readable and empty.
    probe(target).map_err(|err| unreachable_at(target.display(), &err))?;
    let move_lock = match acquire_move_lock(target, lock_timeout) {
        Err(err @ StoreError::DatabaseMoveInProgress { .. }) => return Err(err),
        other => other,
    };
    let (move_lock, lock_error) = match move_lock {
        Ok(file) => (Some(file), None),
        Err(err) => (None, Some(err)),
    };
    let database = choose_database(target, legacy, lock_error, rename)?;
    Ok(PreparedDatabase {
        database,
        _move_lock: move_lock,
    })
}

/// Decides which database to open. Without the move lock (`lock_error`), nothing
/// is moved.
fn choose_database(
    target: &Path,
    legacy: Result<&Path, &str>,
    lock_error: Option<StoreError>,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> StoreResult<DefaultDatabase> {
    let at_target = |status| DefaultDatabase {
        path: target.to_path_buf(),
        status,
    };
    // An interrupted recovery can have left the database without its main file or
    // its WAL. The code that opens it repairs that, but only in this place.
    // A folder that cannot be read is dealt with below.
    let recovery_was_interrupted = |path| {
        matches!(
            file_len(&sidecar_path(path, RECOVERY_MARKER_SUFFIX)),
            Ok(Some(_))
        )
    };
    if recovery_was_interrupted(target) {
        return Ok(at_target(DefaultDatabaseStatus::NotChecked));
    }
    if let Ok(legacy) = legacy
        && recovery_was_interrupted(legacy)
    {
        return Ok(DefaultDatabase {
            path: legacy.to_path_buf(),
            status: DefaultDatabaseStatus::MoveFailed {
                reason: "a database recovery there was interrupted".to_owned(),
            },
        });
    }
    let target_file = probe(target).map_err(|err| unreachable_at(target.display(), &err))?;
    let legacy = match legacy {
        Ok(legacy) => legacy,
        Err(location) => {
            let err = io::Error::other("Windows did not return this folder");
            return without_legacy(target, target_file, location.to_owned(), &err).map(at_target);
        }
    };

    match probe(legacy) {
        Err(err) => {
            let location = legacy.display().to_string();
            without_legacy(target, target_file, location, &err).map(at_target)
        }
        Ok(DatabaseFile::Present) => {
            let moved = match lock_error {
                Some(err) => Err(err),
                None => relocate(legacy, target, target_file, rename),
            };
            match moved {
                Ok(status) => Ok(at_target(status)),
                Err(err) => after_failed_move(legacy, target, &err),
            }
        }
        Ok(DatabaseFile::Absent | DatabaseFile::Empty) => {
            if target_file == DatabaseFile::Present {
                return Ok(at_target(DefaultDatabaseStatus::Current));
            }
            // SQLite deletes a WAL beside an empty file when it opens the file.
            set_aside_sidecars(target)?;
            // The copy is beside the target if the kind of profile, and with it the
            // default location, has changed since the move.
            let mut kept_copy = None;
            for place in [legacy, target] {
                if kept_copy.is_none() {
                    kept_copy = newest_kept_copy(place)
                        .map_err(|err| unreachable_at(place.display(), &err))?;
                }
            }
            let Some(kept_copy) = kept_copy else {
                return Ok(at_target(DefaultDatabaseStatus::Current));
            };
            // Starting empty would hide the copy, so a failure here is fatal.
            restore_copy(&kept_copy, target)
                .map_err(|err| unreachable_at(kept_copy.display(), &err))?;
            Ok(at_target(DefaultDatabaseStatus::Restored {
                from: kept_copy,
            }))
        }
    }
}

fn unreachable_at(location: impl ToString, reason: &impl ToString) -> StoreError {
    StoreError::DatabaseUnreachable {
        location: location.to_string(),
        reason: reason.to_string(),
    }
}

/// Uses the new location although the old one could not be examined, but only if
/// that cannot hide an old database behind an empty one.
fn without_legacy(
    target: &Path,
    target_file: DatabaseFile,
    location: String,
    err: &io::Error,
) -> StoreResult<DefaultDatabaseStatus> {
    tracing::warn!(%location, error = %err, "cannot tell whether the old database exists");
    if target_file != DatabaseFile::Present {
        return Err(unreachable_at(location, err));
    }
    match inspect(target) {
        Ok(contents) if contents.former_location_checked => Ok(DefaultDatabaseStatus::Current),
        Ok(contents) if !contents.has_user_content => Err(unreachable_at(location, err)),
        // A database that cannot be read, for example because it is busy, is
        // reported by the code that opens it.
        Ok(_) | Err(_) => Ok(DefaultDatabaseStatus::LegacyUnreachable {
            location,
            reason: err.to_string(),
        }),
    }
}

fn after_failed_move(
    legacy: &Path,
    target: &Path,
    err: &StoreError,
) -> StoreResult<DefaultDatabase> {
    tracing::warn!(
        legacy = %legacy.display(),
        target = %target.display(),
        error = %err,
        "could not move the database"
    );
    let target_file = probe(target).map_err(|err| unreachable_at(target.display(), &err))?;
    let legacy_file = probe(legacy).map_err(|err| unreachable_at(legacy.display(), &err))?;
    let legacy_left = legacy_file == DatabaseFile::Present;

    // A Shale on another computer, which this lock cannot stop, may have finished
    // the move. An unreadable target counts as data so that it is reported.
    if target_file == DatabaseFile::Present
        && (!legacy_left || inspect(target).map_or(true, |contents| contents.has_user_content))
    {
        return Ok(DefaultDatabase {
            path: target.to_path_buf(),
            status: DefaultDatabaseStatus::Current,
        });
    }
    if legacy_left {
        return Ok(DefaultDatabase {
            path: legacy.to_path_buf(),
            status: DefaultDatabaseStatus::MoveFailed {
                reason: err.to_string(),
            },
        });
    }
    // It was there a moment ago, so neither path may be created empty.
    Err(unreachable_at(legacy.display(), err))
}

fn relocate(
    legacy: &Path,
    target: &Path,
    target_file: DatabaseFile,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> StoreResult<DefaultDatabaseStatus> {
    if target_file == DatabaseFile::Present
        && let Some(status) = resolve_two_databases(legacy, target)
    {
        return Ok(status);
    }

    reject_symlink_or_non_file(legacy)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(legacy, suffix))?;
    }
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }

    // The files of a prepared restore are named after the database and would stay
    // behind. The restore is finished at the old location first.
    if crate::backup::is_restore_prepared(legacy) {
        return Err(io::Error::other("a restore of this database is not finished yet").into());
    }

    fold_into_single_file(legacy)?;
    let mut set_aside = None;
    if target_file == DatabaseFile::Present {
        // The target has no chats. Replace it only for a database that does.
        if !inspect(legacy)?.has_user_content {
            return Ok(legacy_kept(legacy, target));
        }
        fold_into_single_file(target)?;
        let aside = sidecar_path(target, &format!(".set-aside.{}", uuid::Uuid::now_v7()));
        std::fs::rename(target, &aside)?;
        set_aside = Some(aside);
    }
    set_aside_sidecars(target)?;

    let kept_copy = match rename(legacy, target) {
        Ok(()) => None,
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            Some(copy_across_volumes(legacy, target)?)
        }
        Err(err) => return Err(err.into()),
    };

    // Succeeds only when nothing else, such as a quarantined backup, is left.
    if let Some(parent) = legacy.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    tracing::info!(
        from = %legacy.display(),
        to = %target.display(),
        "moved the database to its new default location"
    );
    Ok(DefaultDatabaseStatus::Moved {
        from: legacy.to_path_buf(),
        kept_copy,
        set_aside,
    })
}

/// Handles files at both locations. Returns `None` if the target has no chats, so
/// that the old database may take its place.
///
/// A cross-volume move that stopped just before renaming its source leaves two
/// identical files, because the target has not been opened since. In that case
/// the old file gets its final name. Any difference leaves both untouched.
fn resolve_two_databases(legacy: &Path, target: &Path) -> Option<DefaultDatabaseStatus> {
    if let (Ok(a), Ok(b)) = (legacy.canonicalize(), target.canonicalize())
        && a == b
    {
        // The directories are linked to each other, so this is one database.
        return Some(DefaultDatabaseStatus::Current);
    }
    match finish_interrupted_copy(legacy, target) {
        Ok(Some(kept_copy)) => {
            tracing::info!(legacy = %legacy.display(), "finished an interrupted database move");
            return Some(DefaultDatabaseStatus::Moved {
                from: legacy.to_path_buf(),
                kept_copy: Some(kept_copy),
                set_aside: None,
            });
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(legacy = %legacy.display(), error = %err, "could not compare the old database");
        }
    }
    // A target that cannot be read is never replaced.
    match inspect(target) {
        Ok(contents) if !contents.has_user_content => None,
        Ok(_) | Err(_) => Some(legacy_kept(legacy, target)),
    }
}

fn legacy_kept(legacy: &Path, target: &Path) -> DefaultDatabaseStatus {
    tracing::warn!(
        legacy = %legacy.display(),
        target = %target.display(),
        "databases exist at the old and the new location; using the new one"
    );
    DefaultDatabaseStatus::LegacyKept {
        legacy: legacy.to_path_buf(),
    }
}

/// What is known about a database file that could be examined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatabaseFile {
    Absent,
    /// Zero bytes. SQLite treats this as a new database and ignores and deletes
    /// a WAL beside it, so there is nothing to read whatever the WAL holds.
    Empty,
    Present,
}

/// Looks for a database file. An error means that nobody can tell.
///
/// Windows reports an unreachable server or share as "not found". The file is
/// therefore absent only if the base folder (two levels up, such as `%APPDATA%`)
/// can be listed and the listing does not lead to the file.
fn probe(path: &Path) -> io::Result<DatabaseFile> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.len() == 0 && meta.is_file() => return Ok(DatabaseFile::Empty),
        Ok(_) => return Ok(DatabaseFile::Present),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let vanished = || io::Error::other("the file is listed but cannot be read");
    let folder = path.parent().ok_or_else(vanished)?;
    let base = folder.parent().ok_or_else(vanished)?;
    if folder_lists(base, folder.file_name())? && folder_lists(folder, path.file_name())? {
        return Err(vanished());
    }
    Ok(DatabaseFile::Absent)
}

/// Whether `folder` has an entry called `name`, ignoring ASCII case as Windows
/// does.
fn folder_lists(folder: &Path, name: Option<&OsStr>) -> io::Result<bool> {
    let Some(name) = name else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    for entry in std::fs::read_dir(folder)? {
        if entry?.file_name().eq_ignore_ascii_case(name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn file_len(path: &Path) -> StoreResult<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Whether the main file alone is missing content held in a `-wal` or
/// `-journal` sidecar.
fn has_pending_journal(path: &Path) -> StoreResult<bool> {
    for suffix in ["-wal", "-journal"] {
        if file_len(&sidecar_path(path, suffix))?.is_some_and(|len| len > 0) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Contents {
    /// Whether the user has created anything in this database.
    has_user_content: bool,
    /// See [`FORMER_LOCATION_CHECKED_KEY`].
    former_location_checked: bool,
}

fn open_existing(path: &Path) -> StoreResult<Connection> {
    // Without SQLITE_OPEN_CREATE, a file that another instance has just moved
    // away is an error instead of a new empty database.
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(DATABASE_BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Reads what a non-empty database file, including its WAL, really contains.
fn inspect(path: &Path) -> StoreResult<Contents> {
    let conn = open_existing(path)?;
    let has_row = |table: &str, condition: &str| -> StoreResult<bool> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(false);
        }
        let query = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {condition})");
        Ok(conn.query_row(&query, [], |row| row.get(0))?)
    };
    let mut has_user_content = false;
    for table in USER_CONTENT_TABLES {
        has_user_content |= has_row(table, "1")?;
    }
    let checked = format!("key = '{FORMER_LOCATION_CHECKED_KEY}'");
    Ok(Contents {
        has_user_content,
        former_location_checked: has_row("app_settings", &checked)?,
    })
}

/// Takes the lock that serializes starts using the same target.
fn acquire_move_lock(target: &Path, timeout: Duration) -> StoreResult<File> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    let lock_path = sidecar_path(target, MOVE_LOCK_SUFFIX);
    reject_symlink_or_non_file(&lock_path)?;
    #[cfg(windows)]
    let file = crate::windows_acl::open_or_create_private_file(&lock_path, true)?;
    #[cfg(not(windows))]
    let file = {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(&lock_path)?
    };
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                crate::db::sleep_for_sqlite_retry(Duration::from_millis(50), "acquire_move_lock");
            }
            Err(TryLockError::WouldBlock) => {
                return Err(StoreError::DatabaseMoveInProgress {
                    target: target.to_path_buf(),
                });
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

fn not_exclusive(path: &Path) -> StoreError {
    StoreError::Io(io::Error::new(
        io::ErrorKind::ResourceBusy,
        format!("database is in use: {}", path.display()),
    ))
}

/// Checkpoints the database and closes it as one file without sidecars.
///
/// Leaves a valid database at `path` whether or not it succeeds.
fn fold_into_single_file(path: &Path) -> StoreResult<()> {
    let conn = open_existing(path)?;
    // Exclusive locking set before the first read keeps the WAL index in heap
    // memory. No `-shm` is needed, so this works on a redirected network folder.
    conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    if busy != 0 {
        return Err(not_exclusive(path));
    }
    // Leaving WAL mode needs sole access and deletes the `-wal` file.
    // `Store::open` turns WAL back on at the new location.
    let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(not_exclusive(path));
    }
    // A crash can leave a `-shm`, which exclusive mode never touches. It is only
    // an index of the WAL that is now gone. Remove it while the exclusive lock
    // still keeps every other process out. If that fails, it is harmless.
    let _ = std::fs::remove_file(sidecar_path(path, "-shm"));
    conn.close().map_err(|(_, err)| err)?;

    if has_pending_journal(path)? {
        return Err(not_exclusive(path));
    }
    Ok(())
}

/// Renames sidecars that have no database, or only an empty file, beside them.
/// SQLite would otherwise delete a leftover `-wal`, or replay it into the database
/// that is about to arrive.
fn set_aside_sidecars(target: &Path) -> StoreResult<()> {
    let id = uuid::Uuid::now_v7();
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let sidecar = sidecar_path(target, suffix);
        if file_len(&sidecar)?.is_some() {
            std::fs::rename(
                &sidecar,
                sidecar_path(target, &format!("{suffix}.orphaned.{id}")),
            )?;
        }
    }
    Ok(())
}

/// Opens the old database file so that, on Windows, no other process can open
/// it until the handle is dropped. Sharing only deletion lets this process
/// rename the file while it still holds the handle.
fn open_guarded(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_DELETE: u32 = 0x4;
        options.share_mode(FILE_SHARE_DELETE);
    }
    options.open(path)
}

/// Copies `legacy` to `target`, then renames `legacy` so that it is no longer
/// taken for the current database. Returns where the original is now.
fn copy_across_volumes(legacy: &Path, target: &Path) -> StoreResult<PathBuf> {
    let mut source = open_guarded(legacy)?;
    // Another process can have reopened the database after it was folded.
    if has_pending_journal(legacy)? {
        return Err(not_exclusive(legacy));
    }
    publish_copy(&mut source, target)?;

    // The target is complete from here on. If the original keeps its name, the
    // next launch renames it or reports two databases.
    Ok(keep_under_final_name(legacy).unwrap_or_else(|err| {
        tracing::warn!(legacy = %legacy.display(), error = %err, "could not rename the old database after copying it");
        legacy.to_path_buf()
    }))
}

/// Writes a verified copy of `source` to `target`, which appears only when it is
/// complete.
fn publish_copy(source: &mut File, target: &Path) -> StoreResult<()> {
    let staging = sidecar_path(target, STAGING_SUFFIX);
    // A partial copy from an interrupted move. The source is still complete.
    match std::fs::remove_file(&staging) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    let published =
        copy_and_verify(source, &staging).and_then(|()| Ok(std::fs::rename(&staging, target)?));
    if let Err(err) = published {
        let _ = std::fs::remove_file(&staging);
        return Err(err);
    }
    Ok(sync_published(target)?)
}

/// Copies a database kept by an earlier move back into use.
fn restore_copy(kept_copy: &Path, target: &Path) -> StoreResult<()> {
    reject_symlink_or_non_file(kept_copy)?;
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    publish_copy(&mut File::open(kept_copy)?, target)
}

/// Renames a database that was copied to its new place. Never replaces a file.
fn keep_under_final_name(legacy: &Path) -> io::Result<PathBuf> {
    let mut kept = sidecar_path(legacy, KEPT_COPY_SUFFIX);
    if std::fs::symlink_metadata(&kept).is_ok() {
        // Version 7 ids sort by time, see `newest_kept_copy`.
        kept = sidecar_path(
            legacy,
            &format!("{KEPT_COPY_SUFFIX}.{}", uuid::Uuid::now_v7()),
        );
    }
    std::fs::rename(legacy, &kept)?;
    Ok(kept)
}

/// Finds the most recent original left by [`keep_under_final_name`].
fn newest_kept_copy(legacy: &Path) -> io::Result<Option<PathBuf>> {
    let (Some(folder), Some(name)) = (legacy.parent(), legacy.file_name()) else {
        return Ok(None);
    };
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        // Also reported for a server that has just gone away, see `probe`.
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let base = folder.parent().ok_or(io::ErrorKind::NotFound)?;
            return if folder_lists(base, folder.file_name())? {
                Err(err)
            } else {
                Ok(None)
            };
        }
        Err(err) => return Err(err),
    };
    let prefix = format!("{}{KEPT_COPY_SUFFIX}", name.to_string_lossy());
    let mut newest: Option<std::ffi::OsString> = None;
    for entry in entries {
        let entry = entry?;
        let candidate = entry.file_name();
        let rest = candidate
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix));
        if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            && entry.metadata()?.len() > 0
            && newest.as_ref().is_none_or(|newest| *newest < candidate)
        {
            newest = Some(candidate);
        }
    }
    Ok(newest.map(|name| folder.join(name)))
}

fn copy_and_verify(source: &mut File, staging: &Path) -> StoreResult<()> {
    #[cfg(windows)]
    let mut copy = crate::windows_acl::create_new_private_file(staging, true)?;
    #[cfg(not(windows))]
    let mut copy = {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(staging)?
    };
    io::copy(source, &mut copy)?;
    copy.sync_all()?;
    if !same_contents(source, &mut copy)? {
        return Err(StoreError::Io(io::Error::other(
            "the copied database does not match the original",
        )));
    }
    Ok(())
}

/// Makes the rename itself durable before the original loses its name.
fn sync_published(target: &Path) -> io::Result<()> {
    OpenOptions::new().write(true).open(target)?.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn finish_interrupted_copy(legacy: &Path, target: &Path) -> StoreResult<Option<PathBuf>> {
    if has_pending_journal(legacy)? || has_pending_journal(target)? {
        return Ok(None);
    }
    // Checked before opening so that two real databases cost no file handles.
    if file_len(legacy)? != file_len(target)? {
        return Ok(None);
    }
    let mut source = open_guarded(legacy)?;
    if !same_contents(&mut source, &mut File::open(target)?)? {
        return Ok(None);
    }
    // The interrupted move may not have reached its own sync.
    sync_published(target)?;
    let kept_copy = keep_under_final_name(legacy)?;
    if file_len(target)?.is_none() {
        // Both paths led to one file, which `canonicalize` did not reveal.
        std::fs::rename(&kept_copy, legacy)?;
        return Ok(None);
    }
    Ok(Some(kept_copy))
}

/// Compares two files from the start, stopping at the first difference.
fn same_contents(a: &mut File, b: &mut File) -> io::Result<bool> {
    const CHUNK: usize = 1 << 20;
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    a.seek(SeekFrom::Start(0))?;
    b.seek(SeekFrom::Start(0))?;
    let (mut left, mut right) = (Vec::new(), Vec::new());
    loop {
        left.clear();
        right.clear();
        a.by_ref().take(CHUNK as u64).read_to_end(&mut left)?;
        b.by_ref().take(CHUNK as u64).read_to_end(&mut right)?;
        if left != right {
            return Ok(false);
        }
        if left.is_empty() {
            return Ok(true);
        }
    }
}

/// Whether `path` is a Windows UNC path such as `\\server\share\shale.db`.
///
/// SQLite's WAL mode needs shared memory on one host and is unsafe there. A
/// mapped drive letter looks local and is not detected.
#[must_use]
pub fn is_windows_network_path(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    let Some(rest) = text.strip_prefix("\\\\") else {
        return false;
    };
    match rest.strip_prefix("?\\") {
        Some(verbatim) => verbatim
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC\\")),
        None => !rest.starts_with(".\\"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use shale_core::{Conversation, Message};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{MemorySecretStore, Store};

    struct Profile {
        _dir: TempDir,
        legacy: PathBuf,
        target: PathBuf,
    }

    impl Profile {
        fn new() -> Self {
            let dir = tempdir().unwrap();
            // Windows always has both base folders.
            for base in ["Roaming", "Local"] {
                std::fs::create_dir(dir.path().join(base)).unwrap();
            }
            let legacy = dir.path().join("Roaming").join("shale").join("shale.db");
            let target = dir.path().join("Local").join("shale").join("shale.db");
            Self {
                _dir: dir,
                legacy,
                target,
            }
        }

        fn former(&self) -> FormerLocation {
            FormerLocation::At(self.legacy.clone())
        }

        fn try_prepare(&self) -> StoreResult<PreparedDatabase> {
            prepare_database_at(&self.target, &self.former())
        }

        fn prepare(&self) -> DefaultDatabase {
            self.try_prepare().unwrap().database
        }

        fn prepare_renaming_with(
            &self,
            rename: impl Fn(&Path, &Path) -> io::Result<()>,
        ) -> DefaultDatabase {
            prepare_with(&self.target, &self.former(), MOVE_LOCK_TIMEOUT, rename)
                .unwrap()
                .database
        }

        fn prepare_across_volumes(&self) -> DefaultDatabase {
            self.prepare_renaming_with(|_, _| Err(io::ErrorKind::CrossesDevices.into()))
        }

        fn at_target(&self, status: DefaultDatabaseStatus) -> DefaultDatabase {
            DefaultDatabase {
                path: self.target.clone(),
                status,
            }
        }

        fn moved(&self) -> DefaultDatabase {
            self.at_target(DefaultDatabaseStatus::Moved {
                from: self.legacy.clone(),
                kept_copy: None,
                set_aside: None,
            })
        }

        fn copied(&self) -> DefaultDatabase {
            self.at_target(DefaultDatabaseStatus::Moved {
                from: self.legacy.clone(),
                kept_copy: Some(self.kept_copy()),
                set_aside: None,
            })
        }

        fn kept(&self) -> DefaultDatabase {
            self.at_target(DefaultDatabaseStatus::LegacyKept {
                legacy: self.legacy.clone(),
            })
        }

        fn kept_copy(&self) -> PathBuf {
            sidecar_path(&self.legacy, KEPT_COPY_SUFFIX)
        }

        /// The old base folder while its server is offline: every access fails.
        fn disconnect(&self) {
            std::fs::rename(self.roaming(), self.roaming().with_extension("offline")).unwrap();
        }

        fn reconnect(&self) {
            std::fs::rename(self.roaming().with_extension("offline"), self.roaming()).unwrap();
        }

        fn roaming(&self) -> &Path {
            self.legacy.parent().unwrap().parent().unwrap()
        }

        /// Opens what startup chose, as the app does.
        fn start(&self) -> DefaultDatabaseStatus {
            let prepared = self.try_prepare().unwrap();
            let store = open(&prepared.database.path);
            record_former_location_check(&store, &prepared.database.status).unwrap();
            prepared.database.status
        }
    }

    fn assert_unreachable(result: StoreResult<PreparedDatabase>) {
        assert!(
            matches!(result, Err(StoreError::DatabaseUnreachable { .. })),
            "{result:?}"
        );
    }

    fn open(path: &Path) -> Store {
        Store::open(path, Arc::new(MemorySecretStore::new())).unwrap()
    }

    fn write_chat(path: &Path, title: &str) {
        add_chat(&open(path), title);
    }

    fn add_chat(store: &Store, title: &str) {
        let conversation = Conversation::new(title);
        store.create_conversation(&conversation).unwrap();
        store
            .insert_message(&Message::user(conversation.id, None, "hello"))
            .unwrap();
    }

    fn titles(path: &Path) -> Vec<String> {
        let store = open(path);
        let conversations = store.list_conversations().unwrap();
        conversations.into_iter().map(|c| c.title).collect()
    }

    /// Reproduces a crash: the newest chat exists only in the `-wal` file.
    fn write_uncheckpointed_chat(path: &Path, title: &str) {
        write_uncheckpointed_chat_after(path, &[], title);
    }

    /// The same, with chats that are already in the main file.
    fn write_uncheckpointed_chat_after(path: &Path, in_main_file: &[&str], title: &str) {
        let scratch = tempdir().unwrap();
        let live = scratch.path().join("live.db");
        let store = open(&live);
        for title in in_main_file {
            add_chat(&store, title);
        }
        crate::checkpoint_store_wal(&store).unwrap();
        add_chat(&store, title);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(&live, path).unwrap();
        for suffix in ["-wal", "-shm"] {
            std::fs::copy(sidecar_path(&live, suffix), sidecar_path(path, suffix)).unwrap();
        }
        assert!(has_pending_journal(path).unwrap());
    }

    fn assert_no_files_at(path: &Path) {
        assert!(!path.exists());
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            assert!(!sidecar_path(path, suffix).exists(), "left {suffix}");
        }
    }

    #[test]
    fn a_database_whose_recovery_was_interrupted_is_not_moved() {
        // Only the WAL is left at the old place, and the marker names the rest.
        let profile = Profile::new();
        std::fs::create_dir_all(profile.legacy.parent().unwrap()).unwrap();
        std::fs::write(sidecar_path(&profile.legacy, "-wal"), "wal").unwrap();
        let marker = sidecar_path(&profile.legacy, RECOVERY_MARKER_SUFFIX);
        std::fs::write(&marker, "{}").unwrap();
        let chosen = profile.prepare();
        assert_eq!(chosen.path, profile.legacy);
        assert!(matches!(
            chosen.status,
            DefaultDatabaseStatus::MoveFailed { .. }
        ));
        assert!(marker.exists() && !profile.target.exists());

        std::fs::create_dir_all(profile.target.parent().unwrap()).unwrap();
        std::fs::write(sidecar_path(&profile.target, RECOVERY_MARKER_SUFFIX), "{}").unwrap();
        assert_eq!(
            profile.prepare(),
            profile.at_target(DefaultDatabaseStatus::NotChecked)
        );
    }

    #[test]
    fn moves_database_with_uncheckpointed_wal() {
        let profile = Profile::new();
        write_uncheckpointed_chat(&profile.legacy, "only in wal");

        assert_eq!(profile.prepare(), profile.moved());
        assert_no_files_at(&profile.legacy);
        assert!(!profile.legacy.parent().unwrap().exists());
        assert_eq!(titles(&profile.target), ["only in wal"]);
        // The next launch has nothing left to do.
        assert_eq!(profile.prepare().status, DefaultDatabaseStatus::Current);
    }

    #[test]
    fn moves_database_across_volumes_and_replaces_partial_copy() {
        let profile = Profile::new();
        write_uncheckpointed_chat(&profile.legacy, "far away");
        let staging = sidecar_path(&profile.target, STAGING_SUFFIX);
        std::fs::create_dir_all(staging.parent().unwrap()).unwrap();
        std::fs::write(&staging, b"SQLite format 3\0 interrupted").unwrap();

        assert_eq!(profile.prepare_across_volumes(), profile.copied());
        assert_no_files_at(&profile.legacy);
        assert_eq!(titles(&profile.kept_copy()), ["far away"]);
        assert!(!staging.exists());
        assert_eq!(titles(&profile.target), ["far away"]);
    }

    #[test]
    fn finishes_a_copy_interrupted_before_the_old_file_was_deleted() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "copied");
        fold_into_single_file(&profile.legacy).unwrap();
        std::fs::create_dir_all(profile.target.parent().unwrap()).unwrap();
        std::fs::copy(&profile.legacy, &profile.target).unwrap();

        assert_eq!(profile.prepare(), profile.copied());
        assert_no_files_at(&profile.legacy);
        assert_eq!(titles(&profile.target), ["copied"]);
        assert_eq!(titles(&profile.kept_copy()), ["copied"]);
    }

    #[test]
    fn keeps_both_databases_when_they_differ() {
        let profile = Profile::new();
        write_chat(&profile.target, "new");
        write_uncheckpointed_chat(&profile.legacy, "old");

        assert_eq!(profile.prepare(), profile.kept());
        assert_eq!(titles(&profile.target), ["new"]);
        assert_eq!(titles(&profile.legacy), ["old"]);
    }

    #[test]
    fn keeps_both_when_only_a_wal_tells_them_apart() {
        let profile = Profile::new();
        write_uncheckpointed_chat_after(&profile.legacy, &["in both"], "in the wal");
        std::fs::create_dir_all(profile.target.parent().unwrap()).unwrap();
        std::fs::copy(&profile.legacy, &profile.target).unwrap();

        assert_eq!(profile.prepare(), profile.kept());
        assert_eq!(titles(&profile.legacy).len(), 2);
        assert_eq!(titles(&profile.target), ["in both"]);
    }

    #[test]
    fn uses_old_location_while_another_connection_holds_it() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "busy");
        let other = open(&profile.legacy);

        let prepared = profile.prepare();
        assert_eq!(prepared.path, profile.legacy);
        assert!(matches!(
            prepared.status,
            DefaultDatabaseStatus::MoveFailed { .. }
        ));
        assert!(!profile.target.exists());
        // The other instance keeps working, and the next launch moves the file.
        other
            .create_conversation(&Conversation::new("still writable"))
            .unwrap();
        drop(other);
        assert_eq!(profile.prepare(), profile.moved());
        assert_eq!(titles(&profile.target).len(), 2);
    }

    #[test]
    fn a_prepared_restore_is_finished_before_the_move_305() {
        let profile = Profile::new();
        let backup = profile.roaming().join("backup.db");
        let store = open(&profile.legacy);
        add_chat(&store, "in the backup");
        store.backup_to_path(&backup).unwrap();
        add_chat(&store, "after the backup");
        crate::prepare_restore(&backup, &profile.legacy).unwrap();
        drop(store);

        let prepared = profile.prepare();
        assert_eq!(prepared.path, profile.legacy);
        let finished = crate::finish_pending_restore(&prepared.path).unwrap();
        assert!(
            matches!(finished, crate::PendingRestore::Finished(_)),
            "{finished:?}"
        );

        assert_eq!(profile.prepare(), profile.moved());
        assert_eq!(titles(&profile.target), ["in the backup"]);
    }

    #[test]
    fn failed_rename_keeps_the_old_database_usable() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "safe");

        let prepared =
            profile.prepare_renaming_with(|_, _| Err(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(prepared.path, profile.legacy);
        assert_eq!(titles(&profile.legacy), ["safe"]);
    }

    #[test]
    fn uses_target_when_another_instance_finished_the_move_first() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "raced");

        let prepared = profile.prepare_renaming_with(|from, to| {
            std::fs::rename(from, to)?;
            Err(io::ErrorKind::NotFound.into())
        });
        assert_eq!(prepared.path, profile.target);
        assert_eq!(prepared.status, DefaultDatabaseStatus::Current);
        assert_eq!(titles(&profile.target), ["raced"]);
    }

    #[test]
    fn corrupt_old_database_is_left_for_startup_recovery() {
        let profile = Profile::new();
        std::fs::create_dir_all(profile.legacy.parent().unwrap()).unwrap();
        let garbage = [b'x'; 8192];
        std::fs::write(&profile.legacy, garbage).unwrap();

        assert_eq!(profile.prepare().path, profile.legacy);
        assert_eq!(std::fs::read(&profile.legacy).unwrap(), garbage);
    }

    #[test]
    fn empty_target_and_orphaned_wal_do_not_hide_or_damage_old_data() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "real");
        let target_dir = profile.target.parent().unwrap();
        std::fs::create_dir_all(target_dir).unwrap();

        // A stray WAL without a database must not be replayed into the new file.
        let stray = tempdir().unwrap();
        let stray_db = stray.path().join("stray.db");
        write_uncheckpointed_chat(&stray_db, "stray");
        let orphan = std::fs::read(sidecar_path(&stray_db, "-wal")).unwrap();
        std::fs::write(sidecar_path(&profile.target, "-wal"), &orphan).unwrap();

        assert_eq!(profile.prepare(), profile.moved());
        assert_eq!(titles(&profile.target), ["real"]);
        let kept = std::fs::read_dir(target_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.to_string_lossy().contains("-wal.orphaned."))
            .expect("orphaned WAL is kept under another name");
        assert_eq!(std::fs::read(kept).unwrap(), orphan);

        // A zero-byte file left by a crash during creation holds no data.
        let profile = Profile::new();
        write_chat(&profile.legacy, "real");
        std::fs::create_dir_all(profile.target.parent().unwrap()).unwrap();
        std::fs::write(&profile.target, b"").unwrap();
        assert_eq!(profile.prepare(), profile.moved());
        assert_eq!(titles(&profile.target), ["real"]);
    }

    #[test]
    fn does_nothing_without_an_old_database() {
        let profile = Profile::new();
        let current = profile.at_target(DefaultDatabaseStatus::Current);
        assert_eq!(profile.prepare(), current);
        assert!(!profile.target.exists());
        // A folder without a database is as good as no folder.
        std::fs::create_dir(profile.legacy.parent().unwrap()).unwrap();
        assert_eq!(profile.prepare(), current);

        // With a single default location there is nothing to look at or to lock.
        let elsewhere = profile.roaming().join("missing").join("shale.db");
        let prepared = prepare_database_at(&elsewhere, &FormerLocation::None).unwrap();
        assert_eq!(prepared.database.path, elsewhere);
        assert_eq!(prepared.database.status, DefaultDatabaseStatus::NotChecked);
        assert!(!elsewhere.parent().unwrap().exists());
    }

    #[test]
    fn unreachable_old_database_is_not_replaced_and_is_found_again() {
        let profile = Profile::new();
        write_uncheckpointed_chat(&profile.legacy, "on the server");
        profile.disconnect();

        assert_unreachable(profile.try_prepare());
        assert_unreachable(prepare_database_at(
            &profile.target,
            &FormerLocation::Unresolved {
                location: "%APPDATA%".to_owned(),
            },
        ));
        assert_no_files_at(&profile.target);

        profile.reconnect();
        assert_eq!(profile.prepare(), profile.moved());
        assert_eq!(titles(&profile.target), ["on the server"]);
    }

    #[test]
    fn a_folder_that_is_listed_but_unreadable_is_not_absent() {
        let profile = Profile::new();
        // A file where the folder should be: listed, but nothing can be read.
        std::fs::write(profile.legacy.parent().unwrap(), b"not a folder").unwrap();
        assert_unreachable(profile.try_prepare());
        assert_no_files_at(&profile.target);
    }

    #[test]
    fn unreachable_target_is_not_created() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "local");
        // The default is on the server for a roaming profile.
        let target = profile
            .roaming()
            .join("offline")
            .join("shale")
            .join("shale.db");
        assert_unreachable(prepare_database_at(&target, &profile.former()));
        assert!(!profile.roaming().join("offline").exists());
        assert_eq!(titles(&profile.legacy), ["local"]);
    }

    #[test]
    fn chats_written_before_the_old_location_was_seen_are_opened_with_a_notice() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "server");
        write_chat(&profile.target, "local");
        profile.disconnect();
        assert!(matches!(
            profile.start(),
            DefaultDatabaseStatus::LegacyUnreachable { .. }
        ));
        // Opening it did not settle the question, so the old one is still found.
        assert!(matches!(
            profile.start(),
            DefaultDatabaseStatus::LegacyUnreachable { .. }
        ));
        profile.reconnect();
        assert_eq!(profile.prepare(), profile.kept());
    }

    #[test]
    fn a_checked_database_starts_offline_even_without_chats() {
        let profile = Profile::new();
        assert_eq!(profile.start(), DefaultDatabaseStatus::Current);
        profile.disconnect();
        assert_eq!(profile.start(), DefaultDatabaseStatus::Current);
    }

    #[test]
    fn chatless_database_from_an_offline_start_makes_way_for_the_old_one() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "history");
        // Earlier versions created this when `%APPDATA%` could not be resolved.
        open(&profile.target)
            .create_conversation(&Conversation::new("New chat"))
            .unwrap();
        profile.disconnect();
        assert_unreachable(profile.try_prepare());
        profile.reconnect();

        let prepared = profile.prepare();
        let DefaultDatabaseStatus::Moved {
            set_aside: Some(set_aside),
            ..
        } = prepared.status
        else {
            panic!("{prepared:?}");
        };
        assert_eq!(titles(&profile.target), ["history"]);
        assert_eq!(titles(&set_aside), ["New chat"]);
    }

    #[test]
    fn chatless_database_stays_usable_when_replacing_it_fails() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "history");
        drop(open(&profile.target));
        let prepared =
            profile.prepare_renaming_with(|_, _| Err(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(prepared.path, profile.legacy);
        assert_eq!(titles(&profile.legacy), ["history"]);
        assert_eq!(profile.prepare(), profile.moved());
    }

    #[test]
    fn two_databases_without_chats_are_both_left_alone() {
        let profile = Profile::new();
        drop(open(&profile.legacy));
        drop(open(&profile.target));
        assert_eq!(profile.prepare(), profile.kept());
    }

    #[test]
    fn kept_original_is_used_when_the_local_files_are_gone() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "history");
        assert_eq!(profile.prepare_across_volumes(), profile.copied());
        // Another computer, or one that deleted the local profile.
        std::fs::remove_dir_all(profile.target.parent().unwrap()).unwrap();

        assert_eq!(
            profile.prepare(),
            profile.at_target(DefaultDatabaseStatus::Restored {
                from: profile.kept_copy()
            })
        );
        assert_eq!(titles(&profile.target), ["history"]);
        assert_eq!(titles(&profile.kept_copy()), ["history"]);

        // The default is the other folder once the profile becomes a roaming one.
        std::fs::remove_dir_all(profile.target.parent().unwrap()).unwrap();
        let local = FormerLocation::At(profile.target.clone());
        let roaming = prepare_database_at(&profile.legacy, &local).unwrap();
        assert_eq!(roaming.database.path, profile.legacy);
        drop(roaming);
        assert_eq!(titles(&profile.legacy), ["history"]);
        std::fs::remove_file(&profile.legacy).unwrap();

        // A later original gets its own name, and the newest one is used.
        write_chat(&profile.legacy, "later");
        profile.prepare_across_volumes();
        assert_eq!(titles(&profile.kept_copy()), ["history"]);
        std::fs::remove_dir_all(profile.target.parent().unwrap()).unwrap();
        profile.prepare();
        assert_eq!(titles(&profile.target), ["later"]);
    }

    #[test]
    fn empty_file_with_a_wal_holds_no_database() {
        // This is what SQLite itself does with such a pair.
        let dir = tempdir().unwrap();
        let sample = dir.path().join("sample.db");
        write_uncheckpointed_chat(&sample, "lost");
        std::fs::write(&sample, b"").unwrap();
        let wal = sidecar_path(&sample, "-wal");
        let wal_bytes = std::fs::read(&wal).unwrap();
        assert!(!inspect(&sample).unwrap().has_user_content);
        assert!(!wal.exists(), "SQLite deletes the WAL");

        let leave_empty_pair = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
            std::fs::write(sidecar_path(path, "-wal"), &wal_bytes).unwrap();
        };
        let set_aside_wal = |path: &Path| {
            std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.to_string_lossy().contains("-wal.orphaned."))
                .map(|path| std::fs::read(path).unwrap())
        };

        // At the new place it does not win over the old database.
        let profile = Profile::new();
        write_chat(&profile.legacy, "real");
        leave_empty_pair(&profile.target);
        assert_eq!(profile.prepare(), profile.moved());
        assert_eq!(titles(&profile.target), ["real"]);
        assert_eq!(set_aside_wal(&profile.target), Some(wal_bytes.clone()));

        // Without an old database, the WAL is still saved from SQLite.
        let profile = Profile::new();
        leave_empty_pair(&profile.target);
        assert_eq!(profile.start(), DefaultDatabaseStatus::Current);
        assert_eq!(set_aside_wal(&profile.target), Some(wal_bytes.clone()));

        // At the old place it is not moved and not changed.
        let profile = Profile::new();
        leave_empty_pair(&profile.legacy);
        assert_eq!(profile.start(), DefaultDatabaseStatus::Current);
        assert_eq!(
            std::fs::read(sidecar_path(&profile.legacy, "-wal")).unwrap(),
            wal_bytes
        );
    }

    #[test]
    fn second_start_waits_until_the_first_has_opened_the_database() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "shared");
        let first = profile.try_prepare().unwrap();
        let second = prepare_with(
            &profile.target,
            &profile.former(),
            Duration::ZERO,
            |_, _| panic!("a second start must not move anything"),
        );
        assert!(
            matches!(second, Err(StoreError::DatabaseMoveInProgress { .. })),
            "{second:?}"
        );
        drop(first);
        assert_eq!(profile.prepare().status, DefaultDatabaseStatus::Current);
    }

    #[cfg(unix)]
    #[test]
    fn linked_directories_are_recognised_as_one_database() {
        let profile = Profile::new();
        write_chat(&profile.target, "only copy");
        fold_into_single_file(&profile.target).unwrap();
        let legacy_dir = profile.legacy.parent().unwrap();
        std::fs::create_dir_all(legacy_dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(profile.target.parent().unwrap(), legacy_dir).unwrap();

        assert_eq!(profile.prepare().status, DefaultDatabaseStatus::Current);
        assert_eq!(titles(&profile.target), ["only copy"]);
    }

    #[test]
    fn detects_windows_network_paths() {
        for network in [
            r"\\server\share\shale.db",
            "//server/share/shale.db",
            r"\\?\UNC\server\share\shale.db",
        ] {
            assert!(is_windows_network_path(Path::new(network)), "{network}");
        }
        for local in [
            r"C:\Users\me\AppData\Local\shale\shale.db",
            r"\\?\C:\shale.db",
            r"\\.\C:\shale.db",
            "shale.db",
            "/home/me/shale.db",
            ":memory:",
        ] {
            assert!(!is_windows_network_path(Path::new(local)), "{local}");
        }
    }
}
