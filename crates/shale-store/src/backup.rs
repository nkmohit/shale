//! Backup and restore of the whole database file.
//!
//! A backup is one compacted SQLite file made with `VACUUM INTO`, so it includes what is
//! only in the `-wal`. It holds every chat in plain text, but no provider key: keys live in
//! the [`shale_core::SecretStore`].
//!
//! # Restore
//!
//! At every moment of a restore, a stop leaves either the old or the new database whole:
//!
//! 1. The backup is copied and checked in a private folder next to the database. A marker
//!    file, `<database>.restore-pending`, then records the restore. Nothing else changed.
//! 2. The old database is folded into one file. This needs sole access, so it fails while
//!    any program has the database open.
//! 3. The old database also gets the name `<database>.pre-restore.<UTC time>`.
//! 4. The new file is renamed over the database in one step.
//! 5. The marker and the private folder are removed.
//!
//! A database that is too damaged for step 2 keeps its `-wal` and `-journal` instead: they
//! get the new name in step 3 too, and leave their old one just before step 4. SQLite would
//! otherwise replay them into the new database.
//!
//! [`finish_pending_restore`] runs before the database is opened at startup. It completes a
//! restore that has its marker, whether it was stopped or prepared in Settings.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::db::{
    SQLITE_SIDECAR_SUFFIXES, Store, TempFileGuard, flush_or_fall_back, is_name_taken,
    reject_symlink_or_non_file, sidecar_path,
};
#[cfg(unix)]
use crate::db::{o_nofollow_flag, o_nonblock_flag};
use crate::error::{StoreError, StoreResult};
use crate::integrity::{is_corrupt_store_error, is_locked_store_error};
use crate::migrations;

/// Standard 16-byte magic header present at byte 0 of every SQLite 3 database.
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Added to the database path for the file that records a restore.
const MARKER_SUFFIX: &str = ".restore-pending";
/// Newest marker layout that this build understands.
const MARKER_VERSION: u32 = 1;

const STAGED_FILE_NAME: &str = "restore.db";
const STAGING_LOCK_NAME: &str = "lock";
const BACKUP_STAGING_PREFIX: &str = ".shale-backup-";
const STAGING_SUFFIX: &str = ".d";

/// How long to wait for another process that is finishing the same restore.
const MARKER_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Files that hold data of a database, main file last. The `-shm` is left out, because it
/// is only an index of the `-wal` that SQLite rebuilds.
const DATA_FILE_SUFFIXES: [&str; 3] = ["-wal", "-journal", ""];

/// What a backup does when its destination already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingFile {
    /// Fail and leave the file as it is.
    Keep,
    /// Replace it. Only for a user who asked for exactly that.
    Replace,
}

/// Summary returned by [`Store::backup_to_path`], [`backup_database_file`], and
/// [`verify_backup_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    /// Path of the verified SQLite backup file.
    pub destination: PathBuf,
    /// Size of the backup file in bytes.
    pub bytes: u64,
    /// Shale schema version recorded in `schema_migrations`.
    pub schema_version: i64,
}

/// Summary returned by [`restore_database_from_backup`] and [`finish_pending_restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Backup that was restored.
    pub source_backup: PathBuf,
    /// Database that it was restored to.
    pub target_db: PathBuf,
    /// Where the previous database is now, or `None` if there was none.
    pub previous_db_backup: Option<PathBuf>,
    /// Size of the restored database file in bytes.
    pub bytes: u64,
    /// Shale schema version recorded in the restored database.
    pub schema_version: i64,
}

/// What [`finish_pending_restore`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingRestore {
    /// No restore was waiting.
    None,
    /// The backup is now the database.
    Finished(RestoreReport),
    /// Another program has the database open. The restore still waits for the next start.
    InUse,
    /// The restore failed and was given up. The previous database is unchanged.
    Abandoned { reason: String },
}

impl Store {
    /// Writes a compacted and checked copy of this database to `dest` with `VACUUM INTO`.
    ///
    /// Includes everything committed so far, also what is only in the `-wal`. A database on
    /// disk is read through a connection of its own, so chats can be saved meanwhile.
    ///
    /// Never replaces a file. Also refuses symlinks, the database itself and its sidecars,
    /// and a name with sidecars of another database. The copy is made in a private folder
    /// next to `dest`, so `dest` appears only when it is complete.
    pub fn backup_to_path(&self, dest: &Path) -> StoreResult<BackupReport> {
        write_backup(self.path(), dest, ExistingFile::Keep, |_, copy| {
            let copy = path_to_utf8_str(copy, "backup staging")?;
            let vacuum = |conn: &Connection| -> StoreResult<()> {
                conn.execute("VACUUM INTO ?1", [copy])?;
                Ok(())
            };
            match self.path() {
                Some(path) => vacuum(&open_read_only(path)?),
                None => self.with_conn(|conn| vacuum(conn)),
            }
        })
    }
}

/// Like [`Store::backup_to_path`], for a database that is not open in this process.
///
/// Opens `source_db` read-only and never migrates or seeds it. Rejects a file that is
/// empty, damaged, or not a Shale database.
///
/// Must not be called for a database that this process has open: closing a file drops
/// every lock that the process holds on it on macOS and Linux.
pub fn backup_database_file(
    source_db: &Path,
    dest: &Path,
    existing: ExistingFile,
) -> StoreResult<BackupReport> {
    validate_backup_or_target_path(source_db, "backup source database")?;
    validate_backup_or_target_path(dest, "backup destination")?;
    validate_backup_destination(Some(source_db), dest, existing)?;
    validate_sqlite_file_header(source_db, "backup source database")?;

    // Fail before creating folders if the file is not a Shale database. A database that
    // cannot be opened in place is checked later, on its private copy.
    let in_place = open_read_only(source_db).and_then(|c| validate_shale_schema_on_conn(&c));
    if let Err(err) = in_place
        && !needs_private_copy(&err)
    {
        return Err(err);
    }

    write_backup(
        Some(source_db),
        dest,
        existing,
        |staging_dir, copy| match snapshot_into(source_db, copy) {
            Err(err) if needs_private_copy(&err) => {
                remove_file_if_exists(copy)?;
                snapshot_private_copy_into(source_db, staging_dir, copy)
            }
            result => result,
        },
    )
}

fn write_backup(
    source_path: Option<&Path>,
    dest: &Path,
    existing: ExistingFile,
    write_copy: impl FnOnce(&Path, &Path) -> StoreResult<()>,
) -> StoreResult<BackupReport> {
    let parent = validate_backup_or_target_path(dest, "backup destination")?;
    validate_backup_destination(source_path, dest, existing)?;
    ensure_parent_dir_preserving_existing_mode(parent, "backup")?;

    remove_abandoned_staging_dirs(parent, BACKUP_STAGING_PREFIX, None);
    let staging = StagingDir::create(parent, BACKUP_STAGING_PREFIX)?;
    let copy = staging.path.join("backup.db");
    write_copy(&staging.path, &copy)?;
    make_private_and_sync(&copy)?;
    let verified = verify_backup_file(&copy)?;

    // Again, because the copy can take a while.
    validate_backup_destination(source_path, dest, existing)?;
    let mut copy = TempFileGuard::new(copy);
    match existing {
        ExistingFile::Replace => copy.persist(dest)?,
        ExistingFile::Keep => persist_without_replacing(&mut copy, dest)?,
    }
    sync_dir(parent);

    Ok(BackupReport {
        destination: dest.to_path_buf(),
        ..verified
    })
}

/// Moves `file` to `dest`, or fails if that name is taken.
fn persist_without_replacing(file: &mut TempFileGuard, dest: &Path) -> StoreResult<()> {
    match file.persist_new(dest) {
        Ok(()) => Ok(()),
        Err(err) if is_name_taken(&err, dest) => Err(already_exists(dest)),
        // Not every file system has a no-replace rename.
        Err(_) if file.persist_over_placeholder(dest)? => Ok(()),
        Err(_) => Err(already_exists(dest)),
    }
}

fn already_exists(path: &Path) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("`{}` already exists and was not changed", path.display()),
    ))
}

fn invalid_input(message: String) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

/// Checks that `path` is a complete Shale database in one file.
///
/// It must be a regular file without `-wal`, `-shm`, or `-journal` next to it, pass
/// `PRAGMA quick_check(1)`, and have a schema version that this build supports.
pub fn verify_backup_file(path: &Path) -> StoreResult<BackupReport> {
    let bytes = validate_sqlite_file_header(path, "backup file")?;
    reject_existing_sidecars(path, "standalone backup file")?;

    crate::integrity::quick_check_readonly_path(path, None)?;
    let schema_version = validate_shale_schema_on_conn(&open_read_only(path)?)?;

    Ok(BackupReport {
        destination: path.to_path_buf(),
        bytes,
        schema_version,
    })
}

/// A point in a restore. Tests stop or fail the restore there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreStep {
    /// The new file is complete and checked.
    NewDatabaseChecked,
    /// The marker is written, so the next start finishes the restore.
    MarkerWritten,
    /// The old database is one file, or is known to be too damaged for that.
    OldDatabaseFolded,
    /// The old database has its second name.
    OldDatabaseKept,
    /// Only the main file of the old database still has the original name.
    OldSidecarsRemoved,
    /// The new file has replaced the old one. Errors no longer count.
    Exchanged,
    MarkerRemoved,
}

type OnStep<'a> = &'a mut dyn FnMut(RestoreStep) -> StoreResult<()>;

/// Replaces the database at `target_db_path` with a checked copy of `backup_path`.
///
/// `backup_path` is only read. It can be a backup or a plain copy of a database, together
/// with its `-wal` if it has one. The previous database is kept; see [`RestoreReport`].
///
/// An error means that the previous database is unchanged. The one exception says so in its
/// message and is finished by the next [`finish_pending_restore`].
///
/// # Errors
///
/// [`StoreError::InUse`] if another program has the database open. This process must not
/// have it open either: use [`prepare_restore`] in a running app.
pub fn restore_database_from_backup(
    backup_path: &Path,
    target_db_path: &Path,
) -> StoreResult<RestoreReport> {
    restore_with(backup_path, target_db_path, &mut |_| Ok(()))
}

fn restore_with(
    backup_path: &Path,
    target_db: &Path,
    on_step: OnStep<'_>,
) -> StoreResult<RestoreReport> {
    validate_restore_paths(backup_path, target_db)?;
    // An earlier restore that was stopped in the middle must reach a clean state first.
    if exchange_was_started(target_db)?
        && finish_pending_restore(target_db)? == PendingRestore::InUse
    {
        return Err(StoreError::InUse(target_db.to_path_buf()));
    }

    // Preparing replaces a restore that waits for the next start. A running Shale still
    // announces that one, so find out first whether this one will be refused.
    if is_restore_prepared(target_db) && main_file_has_data(target_db)? {
        drop(fold_into_single_file(target_db)?);
    }

    prepare_with(backup_path, target_db, on_step)?;
    let Some(marker) = LockedMarker::open(target_db)? else {
        return Err(StoreError::Io(std::io::Error::other(
            "another Shale process took over this restore",
        )));
    };
    exchange(target_db, &marker.content, on_step).map_err(|failure| {
        if failure.undone
            && let Err(err) = marker.content.remove(target_db)
        {
            tracing::warn!(error = %err, "could not remove the marker of a failed restore");
        }
        failure.error
    })
}

/// Copies and checks `backup_path` next to `target_db_path`, for
/// [`finish_pending_restore`] to install at the next start.
///
/// Leaves the database itself alone and never opens it, so this is safe while it is in use.
/// Replaces a restore that was prepared earlier.
pub fn prepare_restore(backup_path: &Path, target_db_path: &Path) -> StoreResult<()> {
    prepare_with(backup_path, target_db_path, &mut |_| Ok(()))
}

fn prepare_with(backup_path: &Path, target_db: &Path, on_step: OnStep<'_>) -> StoreResult<()> {
    let parent = validate_restore_paths(backup_path, target_db)?;
    validate_sqlite_file_header(backup_path, "backup file")?;
    ensure_parent_dir_preserving_existing_mode(parent, "restore target")?;

    let prefix = restore_staging_prefix(target_db);
    remove_abandoned_staging_dirs(parent, &prefix, Some(target_db));
    let mut staging = StagingDir::create(parent, &prefix)?;
    let staged = staging.path.join(STAGED_FILE_NAME);

    // SQLite creates files next to a database in WAL mode even to read it. That fails in a
    // read-only folder and otherwise leaves litter next to the user's file.
    if uses_wal(backup_path)? || has_any_sqlite_sidecar(backup_path)? {
        snapshot_private_copy_into(backup_path, &staging.path, &staged)?;
    } else {
        snapshot_into(backup_path, &staged)?;
    }
    mark_sync_copy_as_restored(&staged)?;
    make_private_and_sync(&staged)?;
    let verified = verify_backup_file(&staged)?;
    on_step(RestoreStep::NewDatabaseChecked)?;

    cancel_pending_restore(target_db)?;
    let marker = Marker {
        version: MARKER_VERSION,
        staging_dir: staging.name.clone(),
        kept_suffix: free_kept_suffix(target_db),
        replaces_database: main_file_has_data(target_db)?,
        source_backup: backup_path.to_string_lossy().into_owned(),
        bytes: verified.bytes,
        schema_version: verified.schema_version,
    };
    marker.write(target_db, &staging.path)?;
    // From here on the folder belongs to the marker.
    staging.keep = true;
    let stopped = on_step(RestoreStep::MarkerWritten);
    drop(staging);
    if stopped.is_err() {
        cancel_pending_restore(target_db)?;
    }
    stopped
}

/// Returns `true` if a restore of the database at `target_db_path` waits for the next start.
#[must_use]
pub fn is_restore_prepared(target_db_path: &Path) -> bool {
    std::fs::symlink_metadata(Marker::path(target_db_path)).is_ok()
}

/// Gives up a restore that was prepared but not started. Returns `false` if there is none.
pub fn cancel_pending_restore(target_db_path: &Path) -> StoreResult<bool> {
    let Some(marker) = LockedMarker::open(target_db_path)? else {
        return Ok(false);
    };
    if exists(&marker.content.kept_path(target_db_path))? {
        return Err(StoreError::Io(std::io::Error::other(
            "an earlier restore was interrupted; start Shale again to finish it first",
        )));
    }
    // Removes what a stop in the middle of step 3 can leave.
    undo_keep(target_db_path, &marker.content.kept_path(target_db_path))?;
    marker.content.remove(target_db_path)?;
    Ok(true)
}

/// Completes a restore that was prepared in Settings or interrupted.
///
/// Call this before opening the database. Processes that start together wait for each
/// other here.
///
/// # Errors
///
/// Fails only if the state of the restore is unknown. Opening the database could then hide
/// or lose chats, so the caller must not go on.
pub fn finish_pending_restore(target_db_path: &Path) -> StoreResult<PendingRestore> {
    let Some(marker) = LockedMarker::open(target_db_path)? else {
        if let Some(parent) = parent_dir(target_db_path) {
            let prefix = restore_staging_prefix(target_db_path);
            remove_abandoned_staging_dirs(parent, &prefix, Some(target_db_path));
        }
        return Ok(PendingRestore::None);
    };
    let marker = &marker.content;
    let kept = marker.kept_path(target_db_path);
    let staged = marker.staged_path(target_db_path);

    if !exists(&staged)? {
        let kept_old_database = exists(&kept)?;
        // The exchange moves the new file, so without it the exchange is done, unless the
        // old database is still in place or was never given its second name.
        let exchanged = if marker.replaces_database {
            kept_old_database && !is_already_kept(target_db_path, &kept)?
        } else {
            exists(target_db_path)?
        };
        if exchanged {
            if let Err(err) = marker.remove(target_db_path) {
                tracing::warn!(error = %err, "could not remove the marker of a finished restore");
            }
            let previous = kept_old_database.then_some(kept);
            return Ok(PendingRestore::Finished(
                marker.report(target_db_path, previous),
            ));
        }
        undo_keep(target_db_path, &kept)?;
        marker.remove(target_db_path)?;
        return Ok(PendingRestore::Abandoned {
            reason: "the prepared copy of the backup is missing".to_owned(),
        });
    }

    // Time has passed since the copy was checked.
    let result = match verify_backup_file(&staged) {
        Ok(_) => exchange(target_db_path, marker, &mut |_| Ok(())),
        Err(error) => {
            undo_keep(target_db_path, &kept)?;
            Err(Failure {
                error,
                undone: true,
            })
        }
    };
    match result {
        Ok(report) => Ok(PendingRestore::Finished(report)),
        Err(Failure {
            error,
            undone: false,
        }) => Err(error),
        Err(Failure {
            error: StoreError::InUse(_),
            ..
        }) => Ok(PendingRestore::InUse),
        Err(Failure { error, .. }) => {
            marker.remove(target_db_path)?;
            Ok(PendingRestore::Abandoned {
                reason: error.to_string(),
            })
        }
    }
}

/// An error before the new file was in place.
struct Failure {
    error: StoreError,
    /// Whether the old database is as it was. If not, the marker must stay.
    undone: bool,
}

/// Steps 2 to 5 of a restore; see the [module documentation](self). An error means that
/// the new file is not in place.
fn exchange(
    target_db: &Path,
    marker: &Marker,
    on_step: OnStep<'_>,
) -> Result<RestoreReport, Failure> {
    let mut kept = marker.kept_path(target_db);
    let installed = (|| {
        if !exists(&kept)? {
            // A stop in the middle of step 3 can leave the sidecars without the database.
            undo_keep(target_db, &kept)?;
        } else if !is_already_kept(target_db, &kept)? {
            // Something wrote to the database after an earlier attempt kept it. Keep both.
            kept = sidecar_path(target_db, &free_kept_suffix(target_db));
        }
        install_new_file(target_db, marker, &kept, on_step)
    })();
    let had_database = match installed {
        Ok(had_database) => had_database,
        Err(error) => {
            return Err(match undo_keep(target_db, &kept) {
                Ok(()) => Failure {
                    error,
                    undone: true,
                },
                Err(undo) => Failure {
                    error: StoreError::Io(std::io::Error::other(format!(
                        "{error}. This could not be undone ({undo}), so the restore continues when Shale starts again. The previous database is kept at `{}`",
                        kept.display()
                    ))),
                    undone: false,
                },
            });
        }
    };

    // The database is replaced. Nothing below may turn that into an error.
    if let Some(parent) = parent_dir(target_db) {
        sync_dir(parent);
    }
    let _ = on_step(RestoreStep::Exchanged);
    if let Err(err) = marker.remove(target_db) {
        tracing::warn!(error = %err, "database restored, but its marker could not be removed; the next start tries again");
    }
    let _ = on_step(RestoreStep::MarkerRemoved);
    Ok(marker.report(target_db, had_database.then_some(kept)))
}

/// Returns whether there was an old database to keep.
fn install_new_file(
    target_db: &Path,
    marker: &Marker,
    kept: &Path,
    on_step: OnStep<'_>,
) -> StoreResult<bool> {
    reject_symlink_or_non_file(target_db)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(target_db, suffix))?;
    }

    // True if an earlier attempt stopped after keeping the old database.
    let already_kept = is_already_kept(target_db, kept)?;
    let had_database = main_file_has_data(target_db)?;
    let sole_use = if had_database {
        fold_into_single_file(target_db)?
    } else {
        None
    };
    let folded = sole_use.is_some();
    // Windows cannot replace a file that SQLite has open. Elsewhere the lock is held until
    // the exchange, so that no other program can open the old database in between.
    let sole_use = if cfg!(windows) {
        // Shadowing the name alone would keep the connection open until the end.
        drop(sole_use);
        None
    } else {
        sole_use
    };
    on_step(RestoreStep::OldDatabaseFolded)?;

    if !already_kept {
        for suffix in DATA_FILE_SUFFIXES {
            let file = sidecar_path(target_db, suffix);
            if exists(&file)? {
                link_or_copy(&file, &sidecar_path(kept, suffix))?;
            }
        }
        if let Some(parent) = parent_dir(target_db) {
            sync_dir(parent);
        }
    }
    on_step(RestoreStep::OldDatabaseKept)?;

    if folded && has_journal(target_db)? {
        // Another program opened the database after it was folded.
        return Err(StoreError::InUse(target_db.to_path_buf()));
    }
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        remove_file_if_exists(&sidecar_path(target_db, suffix))?;
    }
    on_step(RestoreStep::OldSidecarsRemoved)?;

    std::fs::rename(marker.staged_path(target_db), target_db)?;
    drop(sole_use);
    Ok(had_database)
}

/// Moves the content of the `-wal` into the database file and leaves WAL mode.
///
/// Returns the connection, which locks out every other one until it is dropped, or `None`
/// if the database is too damaged. Its files are unchanged then.
///
/// # Errors
///
/// [`StoreError::InUse`] if any other connection is open, even an idle one: in WAL mode
/// each holds a shared lock.
fn fold_into_single_file(path: &Path) -> StoreResult<Option<Connection>> {
    let fold = || -> StoreResult<Connection> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // If this fails, closing the connection must not write to the damaged files.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        conn.busy_timeout(Duration::from_secs(2))?;
        // Set before the first read, this keeps the index of the WAL in memory.
        conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
        // Finds a file that is not a database before anything is written.
        let read = "SELECT count(*) FROM sqlite_master";
        conn.query_row(read, [], |_| Ok(()))?;
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
        if busy != 0 || !mode.eq_ignore_ascii_case("delete") {
            return Err(StoreError::InUse(path.to_path_buf()));
        }
        // In exclusive mode SQLite keeps the rollback journal of that change on disk. The
        // first read in normal mode removes it. The open transaction then keeps the lock.
        conn.query_row("PRAGMA locking_mode = NORMAL", [], |_| Ok(()))?;
        conn.query_row(read, [], |_| Ok(()))?;
        conn.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(conn)
    };
    match fold() {
        Ok(conn) => Ok(Some(conn)),
        Err(err) if is_locked_store_error(&err) => Err(StoreError::InUse(path.to_path_buf())),
        Err(err) if is_corrupt_store_error(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Reverts everything that [`install_new_file`] does before the exchange.
fn undo_keep(target_db: &Path, kept: &Path) -> StoreResult<()> {
    // A `-wal` belongs to one state of the main file. Beside a main file that another program
    // has changed since, SQLite would replay it and undo those changes.
    let main_unchanged = match (exists(target_db)?, exists(kept)?) {
        (true, true) => same_contents(target_db, kept)?,
        (target_exists, kept_exists) => target_exists == kept_exists,
    };
    let mut kept_files = Vec::new();
    let mut unchanged = true;
    for suffix in DATA_FILE_SUFFIXES {
        let kept_file = sidecar_path(kept, suffix);
        let file = sidecar_path(target_db, suffix);
        if !exists(&kept_file)? {
            continue;
        }
        // The main file never leaves its place, so only a sidecar can be missing.
        if !suffix.is_empty() && main_unchanged && !exists(&file)? {
            link_or_copy(&kept_file, &file)?;
        }
        unchanged &= exists(&file)? && same_contents(&file, &kept_file)?;
        kept_files.push(kept_file);
    }
    if kept_files.is_empty() {
        return Ok(());
    }
    if let Some(parent) = parent_dir(target_db) {
        sync_dir(parent);
    }
    // The second name is not needed any more, unless another program has changed the
    // originals since.
    if unchanged {
        for kept_file in kept_files {
            remove_file_if_exists(&kept_file)?;
        }
    }
    Ok(())
}

/// Returns `true` if `kept` has all data of the database at `db`.
fn is_already_kept(db: &Path, kept: &Path) -> StoreResult<bool> {
    if !exists(db)? || !exists(kept)? {
        return Ok(false);
    }
    for suffix in DATA_FILE_SUFFIXES {
        let file = sidecar_path(db, suffix);
        let kept_file = sidecar_path(kept, suffix);
        if exists(&file)? && !(exists(&kept_file)? && same_contents(&file, &kept_file)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_contents(a: &Path, b: &Path) -> StoreResult<bool> {
    if same_path_or_file(a, b) {
        return Ok(true);
    }
    let (mut a, mut b) = (
        open_regular_readonly_nofollow(a)?,
        open_regular_readonly_nofollow(b)?,
    );
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut chunk_a, mut chunk_b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let read = a.read(&mut chunk_a)?;
        if read == 0 {
            return Ok(true);
        }
        match b.read_exact(&mut chunk_b[..read]) {
            Ok(()) if chunk_a[..read] == chunk_b[..read] => {}
            Ok(()) => return Ok(false),
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(err) => return Err(err.into()),
        }
    }
}

/// Gives the file at `from` the second name `to`, which appears only when it is complete.
/// Copies it where the file system has no hard links, for example exFAT.
fn link_or_copy(from: &Path, to: &Path) -> StoreResult<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(already_exists(to));
        }
        Err(_) => {}
    }
    copy_with_final_name(from, to)
}

fn copy_with_final_name(from: &Path, to: &Path) -> StoreResult<()> {
    let partial = sidecar_path(to, ".partial");
    remove_file_if_exists(&partial)?;
    let mut guard = TempFileGuard::new(partial.clone());
    copy_regular_file_private(from, &partial)?;
    make_private_and_sync(&partial)?;
    guard.persist(to)?;
    Ok(())
}

/// Makes sync recognize the database as a restored one. On Windows it can get the creation
/// time of the file that it replaces, which is all that sync looks at there.
fn mark_sync_copy_as_restored(staged: &Path) -> StoreResult<()> {
    let conn = Connection::open_with_flags(staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let has_sync: bool = conn
        .query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_profile')",
        [],
            |r| r.get(0),
        )
        // The check that follows says what is wrong with the file.
        .unwrap_or(false);
    if has_sync {
        conn.execute("UPDATE sync_profile SET database_file = 'restored'", [])?;
    }
    conn.close().map_err(|(_, err)| err)?;
    Ok(())
}

/// Content of the marker file. Names are relative to the folder of the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    version: u32,
    /// Folder with the checked new file.
    staging_dir: String,
    /// Added to the database path to get the name that the old database is kept under.
    kept_suffix: String,
    /// Whether there was a database when the restore was prepared.
    replaces_database: bool,
    source_backup: String,
    bytes: u64,
    schema_version: i64,
}

impl Marker {
    fn path(target_db: &Path) -> PathBuf {
        sidecar_path(target_db, MARKER_SUFFIX)
    }

    fn staged_path(&self, target_db: &Path) -> PathBuf {
        target_db
            .with_file_name(&self.staging_dir)
            .join(STAGED_FILE_NAME)
    }

    fn kept_path(&self, target_db: &Path) -> PathBuf {
        sidecar_path(target_db, &self.kept_suffix)
    }

    fn report(&self, target_db: &Path, previous_db_backup: Option<PathBuf>) -> RestoreReport {
        RestoreReport {
            source_backup: PathBuf::from(&self.source_backup),
            target_db: target_db.to_path_buf(),
            previous_db_backup,
            bytes: self.bytes,
            schema_version: self.schema_version,
        }
    }

    fn parse(content: &str, target_db: &Path) -> StoreResult<Self> {
        let unreadable = |reason: String| {
            StoreError::corrupt(
                "restore marker",
                format!(
                    "{reason}. Delete `{}` to keep the current database",
                    Self::path(target_db).display()
                ),
            )
        };
        let marker: Self =
            serde_json::from_str(content).map_err(|err| unreadable(err.to_string()))?;
        if marker.version != MARKER_VERSION {
            return Err(unreadable(
                "it was written by another version of Shale".into(),
            ));
        }
        // The names are used to move and delete files, so they must not lead elsewhere.
        let is_plain = |name: &str| !name.contains(['/', '\\']);
        if !is_plain(&marker.staging_dir)
            || !marker
                .staging_dir
                .starts_with(&restore_staging_prefix(target_db))
            || !is_plain(&marker.kept_suffix)
            || !marker.kept_suffix.starts_with(".pre-restore.")
        {
            return Err(unreadable("it has unexpected file names".into()));
        }
        Ok(marker)
    }

    /// Writes the marker in one step. It must not exist yet.
    fn write(&self, target_db: &Path, staging_dir: &Path) -> StoreResult<()> {
        let draft = staging_dir.join("marker.json");
        let mut file = create_private_file(&draft)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        flush_or_fall_back(&file, file.sync_all())?;
        drop(file);
        // The folder entry of the new file must be on disk before the marker names it.
        sync_dir(staging_dir);
        persist_without_replacing(&mut TempFileGuard::new(draft), &Self::path(target_db))?;
        if let Some(parent) = parent_dir(target_db) {
            sync_dir(parent);
        }
        Ok(())
    }

    /// Removes the marker, then the new file.
    fn remove(&self, target_db: &Path) -> StoreResult<()> {
        remove_file_if_exists(&Self::path(target_db))?;
        if let Some(parent) = parent_dir(target_db) {
            sync_dir(parent);
        }
        // Without a marker, the next restore or start removes what is left.
        let _ = std::fs::remove_dir_all(target_db.with_file_name(&self.staging_dir));
        Ok(())
    }
}

/// The marker of a restore, locked against other Shale processes until dropped.
struct LockedMarker {
    content: Marker,
    _file: File,
}

impl LockedMarker {
    /// Returns `None` if there is no marker.
    fn open(target_db: &Path) -> StoreResult<Option<Self>> {
        let path = Marker::path(target_db);
        // Without a folder there is no marker. Opening the database reports the bad path.
        if std::fs::symlink_metadata(&path)
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotADirectory)
        {
            return Ok(None);
        }
        reject_symlink_or_non_file(&path)?;
        let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let deadline = Instant::now() + MARKER_LOCK_TIMEOUT;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(StoreError::InUse(target_db.to_path_buf()));
                }
                Err(TryLockError::Error(err)) => {
                    tracing::debug!(error = %err, "file system has no locks; continuing without");
                    break;
                }
            }
        }
        // The process that held the lock may have finished the restore.
        if !exists(&path)? {
            return Ok(None);
        }
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        if content.is_empty() {
            // Only a name was reserved before the process stopped.
            remove_file_if_exists(&path)?;
            return Ok(None);
        }
        Ok(Some(Self {
            content: Marker::parse(&content, target_db)?,
            _file: file,
        }))
    }
}

/// Returns `true` if a restore stopped after it began to touch the old database.
fn exchange_was_started(target_db: &Path) -> StoreResult<bool> {
    match LockedMarker::open(target_db)? {
        Some(marker) => {
            let marker = &marker.content;
            Ok(exists(&marker.kept_path(target_db))? || !exists(&marker.staged_path(target_db))?)
        }
        None => Ok(false),
    }
}

/// Private folder for a copy of the database. Removed on drop unless `keep` is set.
///
/// Its lock file tells a folder that is in use from one that a stopped process left.
struct StagingDir {
    path: PathBuf,
    name: String,
    lock: Option<File>,
    keep: bool,
}

impl StagingDir {
    fn create(parent: &Path, prefix: &str) -> StoreResult<Self> {
        let name = format!("{prefix}{}{STAGING_SUFFIX}", uuid::Uuid::now_v7());
        let path = parent.join(&name);
        create_private_temp_dir(&path)?;
        let mut staging = Self {
            path,
            name,
            lock: None,
            keep: false,
        };
        let lock = create_private_file(&staging.path.join(STAGING_LOCK_NAME))?;
        // Without lock support nobody can take the lock, so the folder is never removed
        // by another process.
        let _ = lock.try_lock();
        staging.lock = Some(lock);
        Ok(staging)
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        // Windows cannot remove a folder with an open file.
        self.lock = None;
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Name prefix of the restore folders of one database. Other databases can be in the same
/// folder and have a restore of their own.
fn restore_staging_prefix(target_db: &Path) -> String {
    let name = target_db.file_name().unwrap_or_default().to_string_lossy();
    format!(".{name}.restore-")
}

/// Removes folders with a copy of the chats that a stopped process left in `parent`,
/// except the one that the restore marker of `target_db` refers to.
fn remove_abandoned_staging_dirs(parent: &Path, prefix: &str, target_db: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_staging_dir = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix)?.strip_suffix(STAGING_SUFFIX))
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        if !is_staging_dir || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(lock) = OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path().join(STAGING_LOCK_NAME))
        else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        // Looked up only now: a restore writes its marker before it releases this lock.
        let marker = target_db.map(|db| std::fs::read_to_string(Marker::path(db)));
        match marker {
            None => {}
            Some(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
            Some(Ok(content)) if !content.contains(&*name.to_string_lossy()) => {}
            Some(_) => continue,
        }
        drop(lock);
        if let Err(err) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(path = %entry.path().display(), error = %err, "could not remove an abandoned copy of the database");
        }
    }
}

/// Returns a free name for the old database, as a suffix of its path.
fn free_kept_suffix(target_db: &Path) -> String {
    let base = format!(
        ".pre-restore.{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
    );
    let mut suffix = base.clone();
    let mut counter: u32 = 1;
    while db_and_sidecar_paths(&sidecar_path(target_db, &suffix))
        .iter()
        .any(|path| std::fs::symlink_metadata(path).is_ok())
    {
        suffix = format!("{base}.{counter}");
        counter = counter.saturating_add(1);
    }
    suffix
}

fn parent_dir(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

fn exists(path: &Path) -> StoreResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// SQLite deletes a `-wal` that lies next to an empty database, so an empty file must not
/// be opened.
fn main_file_has_data(path: &Path) -> StoreResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.len() > 0),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn has_journal(db: &Path) -> StoreResult<bool> {
    Ok(exists(&sidecar_path(db, "-wal"))? || exists(&sidecar_path(db, "-journal"))?)
}

fn remove_file_if_exists(path: &Path) -> StoreResult<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

/// Makes renames and new names in `dir` survive a power failure, where that is possible.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Err(err) = File::open(dir).and_then(|dir| dir.sync_all()) {
        tracing::debug!(path = %dir.display(), error = %err, "could not sync folder");
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn make_private_and_sync(path: &Path) -> StoreResult<()> {
    #[cfg(windows)]
    let file = crate::windows_acl::open_existing_private_file(path, true)?;
    #[cfg(not(windows))]
    let file = {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file
    };
    flush_or_fall_back(&file, file.sync_all())?;
    Ok(())
}

fn create_private_file(path: &Path) -> StoreResult<File> {
    #[cfg(windows)]
    {
        Ok(crate::windows_acl::create_new_private_file(path, true)?)
    }
    #[cfg(not(windows))]
    {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(o_nofollow_flag());
        }
        Ok(options.open(path)?)
    }
}

fn open_read_only(path: &Path) -> StoreResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Returns `true` if the header says that the database was last used in WAL mode.
fn uses_wal(path: &Path) -> StoreResult<bool> {
    let mut header = [0u8; 20];
    open_regular_readonly_nofollow(path)?.read_exact(&mut header)?;
    Ok(header[18] == 2 || header[19] == 2)
}

/// Returns `true` if SQLite could not read a database in place because it may not create or
/// recover the files next to it.
fn needs_private_copy(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen
            )
    )
}

fn validate_restore_paths<'a>(backup: &Path, target_db: &'a Path) -> StoreResult<&'a Path> {
    validate_backup_or_target_path(backup, "restore backup source")?;
    let parent = validate_backup_or_target_path(target_db, "restore target database")?;
    reject_source_target_overlap(backup, target_db)?;
    reject_symlink_or_non_file(target_db)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(target_db, suffix))?;
    }
    Ok(parent)
}

/// Checks the database at `source_db` and writes a compacted copy to `copy`.
fn snapshot_into(source_db: &Path, copy: &Path) -> StoreResult<()> {
    snapshot_conn_into(&open_read_only(source_db)?, copy)
}

fn snapshot_conn_into(conn: &Connection, copy: &Path) -> StoreResult<()> {
    let copy = path_to_utf8_str(copy, "staging output")?;
    quick_check_on_conn(conn)?;
    validate_shale_schema_on_conn(conn)?;
    conn.execute("VACUUM INTO ?1", [copy])?;
    Ok(())
}

/// Like [`snapshot_into`], but first copies the files of `source_db` into `staging_dir`.
/// SQLite can then recover the `-wal` or `-journal` without touching the originals.
fn snapshot_private_copy_into(
    source_db: &Path,
    staging_dir: &Path,
    copy: &Path,
) -> StoreResult<()> {
    let recovery_dir = staging_dir.join("source");
    create_private_temp_dir(&recovery_dir)?;
    let recovery_db = recovery_dir.join("source.db");
    for suffix in DATA_FILE_SUFFIXES {
        let file = sidecar_path(source_db, suffix);
        reject_symlink_or_non_file(&file)?;
        if exists(&file)? {
            copy_regular_file_private(&file, &sidecar_path(&recovery_db, suffix))?;
        }
    }
    let conn = Connection::open_with_flags(
        &recovery_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    snapshot_conn_into(&conn, copy)?;
    conn.close().map_err(|(_, err)| err)?;
    // A prepared restore keeps the staging folder until the next start.
    std::fs::remove_dir_all(&recovery_dir)?;
    Ok(())
}

fn path_to_utf8_str<'a>(path: &'a Path, label: &str) -> StoreResult<&'a str> {
    path.to_str().ok_or_else(|| {
        invalid_input(format!(
            "{label} path is not valid UTF-8: {}",
            path.display()
        ))
    })
}

fn validate_backup_or_target_path<'a>(path: &'a Path, label: &str) -> StoreResult<&'a Path> {
    if path.as_os_str().is_empty() {
        return Err(invalid_input(format!("{label} path must not be empty")));
    }
    if path.as_os_str() == ":memory:" {
        return Err(invalid_input(format!(
            "{label} must be a filesystem path, not `:memory:`"
        )));
    }
    if let Some(raw) = path.to_str()
        && (raw.trim().is_empty()
            || raw.contains('\0')
            || raw == "."
            || raw == ".."
            || raw.ends_with('/')
            || raw.ends_with('\\'))
    {
        return Err(invalid_input(format!(
            "invalid {label} path: {}",
            path.display()
        )));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| invalid_input(format!("{label} has no filename: {}", path.display())))?;
    if file_name.is_empty() {
        return Err(invalid_input(format!("{label} filename must not be empty")));
    }

    Ok(path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new(".")))
}

/// Ensures `parent` exists as a directory without altering permissions on an
/// already-existing directory. Missing directories are created with owner-only
/// permissions (`0o700` on Unix, protected owner-only DACL on Windows).
fn ensure_parent_dir_preserving_existing_mode(parent: &Path, label: &str) -> StoreResult<()> {
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if !parent.is_dir() && !meta.is_dir() {
                return Err(invalid_input(format!(
                    "{label} parent path is not a directory: {}",
                    parent.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(windows)]
            {
                crate::windows_acl::create_private_dir_all(parent)?;
            }
            #[cfg(not(any(unix, windows)))]
            {
                std::fs::create_dir_all(parent)?;
            }
            Ok(())
        }
        Err(e) => Err(StoreError::Io(e)),
    }
}

fn create_private_temp_dir(dir: &Path) -> StoreResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().mode(0o700).create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        crate::windows_acl::create_private_dir(dir)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir(dir)?;
    }
    Ok(())
}

fn canonical_parent_and_name(path: &Path) -> Option<(PathBuf, std::ffi::OsString)> {
    let file_name = path.file_name()?.to_os_string();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = std::fs::canonicalize(parent).ok()?;
    Some((canonical_parent, file_name))
}

fn same_path_or_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b))
        && ca == cb
    {
        return true;
    }
    if let (Some(pa), Some(pb)) = (canonical_parent_and_name(a), canonical_parent_and_name(b))
        && pa == pb
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b))
            && ma.dev() == mb.dev()
            && ma.ino() == mb.ino()
        {
            return true;
        }
    }
    false
}

fn db_and_sidecar_paths(db_path: &Path) -> [PathBuf; 4] {
    [
        db_path.to_path_buf(),
        sidecar_path(db_path, "-wal"),
        sidecar_path(db_path, "-shm"),
        sidecar_path(db_path, "-journal"),
    ]
}

fn reject_existing_sidecars(path: &Path, label: &str) -> StoreResult<()> {
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let candidate = sidecar_path(path, suffix);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => {
                return Err(invalid_input(format!(
                    "refusing to use {label} `{}` because SQLite sidecar `{}` exists",
                    path.display(),
                    candidate.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
    }
    Ok(())
}

fn validate_backup_destination(
    source_path: Option<&Path>,
    dest: &Path,
    existing: ExistingFile,
) -> StoreResult<()> {
    reject_symlink_or_non_file(dest)?;

    if let Some(src) = source_path {
        for live_component in db_and_sidecar_paths(src) {
            if same_path_or_file(&live_component, dest) {
                return Err(invalid_input(format!(
                    "refusing to back up database onto its active database or sidecar path: {}",
                    dest.display()
                )));
            }
        }
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            if same_path_or_file(src, &sidecar_path(dest, suffix)) {
                return Err(invalid_input(format!(
                    "refusing to write backup to `{}` because its sidecar path collides with source database `{}`",
                    dest.display(),
                    src.display()
                )));
            }
        }
    }

    reject_existing_sidecars(dest, "backup destination")?;
    if existing == ExistingFile::Keep && exists(dest)? {
        return Err(already_exists(dest));
    }
    Ok(())
}

fn reject_source_target_overlap(source: &Path, target: &Path) -> StoreResult<()> {
    for target_component in db_and_sidecar_paths(target) {
        if same_path_or_file(source, &target_component) {
            return Err(invalid_input(format!(
                "backup path `{}` refers to the target database or one of its SQLite sidecars (`{}`)",
                source.display(),
                target_component.display()
            )));
        }
    }
    for source_component in db_and_sidecar_paths(source) {
        if same_path_or_file(&source_component, target) {
            return Err(invalid_input(format!(
                "target database path `{}` refers to the backup or one of its SQLite sidecars (`{}`)",
                target.display(),
                source_component.display()
            )));
        }
    }
    Ok(())
}

fn has_any_sqlite_sidecar(db_path: &Path) -> StoreResult<bool> {
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        if exists(&sidecar_path(db_path, suffix))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open_regular_readonly_nofollow(path: &Path) -> StoreResult<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(o_nofollow_flag() | o_nonblock_flag());
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid_input(format!(
            "refusing to read non-regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn copy_regular_file_private(src_path: &Path, dst_path: &Path) -> StoreResult<()> {
    let mut src = open_regular_readonly_nofollow(src_path)?;
    let mut dst = create_private_file(dst_path)?;
    std::io::copy(&mut src, &mut dst)?;
    Ok(())
}

fn validate_sqlite_file_header(path: &Path, label: &str) -> StoreResult<u64> {
    validate_sqlite_file_header_with_context(path, label, "backup_header")
}

pub(crate) fn validate_sqlite_file_header_with_context(
    path: &Path,
    label: &str,
    context: &'static str,
) -> StoreResult<u64> {
    if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
        return Err(invalid_input(format!(
            "invalid {label} path: {}",
            path.display()
        )));
    }

    reject_symlink_or_non_file(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(invalid_input(format!(
            "refusing to open symlink {label} path: {}",
            path.display()
        )));
    }
    if !meta.file_type().is_file() {
        return Err(invalid_input(format!(
            "refusing to open non-regular {label}: {}",
            path.display()
        )));
    }

    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(path, suffix))?;
    }

    let mut file = open_regular_readonly_nofollow(path)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.is_file() {
        return Err(invalid_input(format!(
            "refusing to open non-regular {label}: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.dev() != fd_meta.dev() || meta.ino() != fd_meta.ino() {
            return Err(invalid_input(format!(
                "{label} changed while opening: {}",
                path.display()
            )));
        }
    }

    let bytes = fd_meta.len();
    if bytes < SQLITE_HEADER_MAGIC.len() as u64 {
        return Err(StoreError::corrupt(
            context,
            format!("{label} is too small to be a valid SQLite 3 database ({bytes} bytes)"),
        ));
    }

    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    if &header != SQLITE_HEADER_MAGIC {
        return Err(StoreError::corrupt(
            context,
            format!("{label} does not start with a valid SQLite 3 header"),
        ));
    }

    Ok(bytes)
}

fn quick_check_on_conn(conn: &Connection) -> StoreResult<()> {
    let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if status.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(StoreError::corrupt("sqlite_quick_check", status))
    }
}

fn validate_shale_schema_on_conn(conn: &Connection) -> StoreResult<i64> {
    validate_shale_schema_on_conn_with_context(conn, "backup_schema")
}

pub(crate) fn validate_shale_schema_on_conn_with_context(
    conn: &Connection,
    context: &'static str,
) -> StoreResult<i64> {
    let schema_version = migrations::current_version(conn)?;
    let latest = migrations::latest_version();
    if schema_version <= 0 {
        return Err(StoreError::corrupt(
            context,
            "database file is not a valid Shale database (missing schema_migrations)",
        ));
    }
    if schema_version > latest {
        return Err(StoreError::SchemaTooNew {
            found: schema_version,
            supported: latest,
        });
    }

    for required_table in ["conversations", "messages"] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [required_table],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StoreError::corrupt(
                context,
                format!("database is missing required Shale table `{required_table}`"),
            ));
        }
    }

    Ok(schema_version)
}

/// Validates read-only that `path` is an existing regular SQLite 3 database
/// (with no symlink or non-regular `-wal`/`-shm`/`-journal` sidecars) that
/// carries a supported Shale schema (`schema_migrations`, `conversations`,
/// `messages`), without modifying file contents, sidecars, or permissions.
pub fn validate_existing_shale_database_readonly(path: &Path) -> StoreResult<i64> {
    validate_sqlite_file_header_with_context(path, "database", "database")?;
    let conn = open_read_only(path)?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    let tx = conn.unchecked_transaction()?;
    let schema_version = validate_shale_schema_on_conn_with_context(&tx, "database")?;
    tx.commit()?;
    Ok(schema_version)
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;

    use shale_core::{Conversation, Message};
    use tempfile::tempdir;

    use super::*;
    use crate::MemorySecretStore;

    const ALL_STEPS: [RestoreStep; 7] = [
        RestoreStep::NewDatabaseChecked,
        RestoreStep::MarkerWritten,
        RestoreStep::OldDatabaseFolded,
        RestoreStep::OldDatabaseKept,
        RestoreStep::OldSidecarsRemoved,
        RestoreStep::Exchanged,
        RestoreStep::MarkerRemoved,
    ];

    /// The database that a restore replaces.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Old {
        /// Its newest chat is only in the `-wal`, as after a crash.
        Healthy,
        /// SQLite cannot open it. Its `-wal` must be kept too.
        Damaged,
        /// Only a `-wal` is left of it.
        Missing,
    }

    const ALL_OLD: [Old; 3] = [Old::Healthy, Old::Damaged, Old::Missing];
    const DAMAGED_MAIN: &[u8] = &[b'x'; 8192];
    const DAMAGED_WAL: &[u8] = b"newest chats of a damaged database";

    fn open(path: &Path) -> Store {
        Store::open(path, Arc::new(MemorySecretStore::new())).unwrap()
    }

    fn add_chat(store: &Store, title: &str) {
        let chat = Conversation::new(title);
        store.create_conversation(&chat).unwrap();
        let message = Message::user(chat.id, None, format!("message in {title}"));
        store.insert_message(&message).unwrap();
    }

    fn titles(path: &Path) -> Vec<String> {
        let chats = open(path).list_conversations().unwrap();
        let mut titles: Vec<String> = chats.into_iter().map(|chat| chat.title).collect();
        titles.sort();
        titles
    }

    fn write_backup_file(path: &Path, title: &str) {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
        add_chat(&store, title);
        store.backup_to_path(path).unwrap();
    }

    fn write_old_database(path: &Path, old: Old) {
        match old {
            Old::Healthy => {
                let source = path.with_file_name("source.db");
                let store = open(&source);
                add_chat(&store, "in main file");
                crate::integrity::checkpoint_store_wal(&store).unwrap();
                add_chat(&store, "only in wal");
                // The files of a process that was killed here.
                std::fs::copy(&source, path).unwrap();
                std::fs::copy(sidecar_path(&source, "-wal"), sidecar_path(path, "-wal")).unwrap();
                drop(store);
                for file in db_and_sidecar_paths(&source) {
                    remove_file_if_exists(&file).unwrap();
                }
            }
            Old::Damaged => {
                std::fs::write(path, DAMAGED_MAIN).unwrap();
                std::fs::write(sidecar_path(path, "-wal"), DAMAGED_WAL).unwrap();
            }
            Old::Missing => {
                std::fs::write(sidecar_path(path, "-wal"), DAMAGED_WAL).unwrap();
            }
        }
    }

    /// Checks that the old database has all its data at `path`.
    fn assert_old_database_at(path: &Path, old: Old) {
        match old {
            Old::Healthy => assert_eq!(titles(path), ["in main file", "only in wal"]),
            Old::Damaged | Old::Missing => {
                assert_eq!(path.exists(), old == Old::Damaged);
                if old == Old::Damaged {
                    assert_eq!(std::fs::read(path).unwrap(), DAMAGED_MAIN);
                }
                assert_eq!(
                    std::fs::read(sidecar_path(path, "-wal")).unwrap(),
                    DAMAGED_WAL
                );
            }
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Main file name of the kept old database, also if only its `-wal` exists.
    fn kept_databases(dir: &Path) -> Vec<PathBuf> {
        let mut kept: Vec<PathBuf> = names(dir)
            .iter()
            .filter(|name| name.contains(".pre-restore."))
            .map(|name| dir.join(name.trim_end_matches("-wal").trim_end_matches("-shm")))
            .collect();
        kept.dedup();
        kept
    }

    fn assert_no_restore_files(dir: &Path) {
        let left: Vec<String> = names(dir)
            .into_iter()
            .filter(|name| name.contains(".restore-") || name.contains(".partial"))
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    const CHILD_FOLDER: &str = "SHALE_TEST_RESTORE_FOLDER";
    const CHILD_STOP: &str = "SHALE_TEST_RESTORE_STOP";
    const EXIT_STOPPED: i32 = 77;
    const EXIT_FAILED: i32 = 78;

    /// Not a test by itself: other tests run it in a process of its own, which ends without
    /// running any cleanup, like a killed one.
    #[test]
    fn child_process() {
        let Some(dir) = std::env::var_os(CHILD_FOLDER).map(PathBuf::from) else {
            return;
        };
        let stop = std::env::var(CHILD_STOP).unwrap();
        let target = dir.join("shale.db");
        let result = if stop == "backup" {
            backup_database_file(&target, &dir.join("new backup.db"), ExistingFile::Keep).map(drop)
        } else {
            restore_with(&dir.join("backup.db"), &target, &mut |step| {
                if format!("{step:?}") == stop {
                    std::process::exit(EXIT_STOPPED);
                }
                Ok(())
            })
            .map(drop)
        };
        std::process::exit(if result.is_ok() { 0 } else { EXIT_FAILED });
    }

    fn child(program: &str, prefix: &[&str], dir: &Path, stop: &str) -> i32 {
        let output = Command::new(program)
            .args(prefix)
            .args(["--exact", "backup::tests::child_process"])
            .env(CHILD_FOLDER, dir)
            .env(CHILD_STOP, stop)
            .output()
            .unwrap();
        output.status.code().unwrap_or(-1)
    }

    #[test]
    fn a_stop_at_any_step_keeps_both_databases_305() {
        let test_binary = std::env::current_exe().unwrap();
        for old in ALL_OLD {
            for step in ALL_STEPS {
                let context = format!("{old:?} database, stopped at {step:?}");
                let dir = tempdir().unwrap();
                let target = dir.path().join("shale.db");
                write_backup_file(&dir.path().join("backup.db"), "from backup");
                write_old_database(&target, old);

                let code = child(
                    test_binary.to_str().unwrap(),
                    &[],
                    dir.path(),
                    &format!("{step:?}"),
                );
                assert_eq!(code, EXIT_STOPPED, "{context}");
                if old != Old::Missing {
                    assert!(target.exists(), "{context}");
                }

                let next_start = finish_pending_restore(&target).unwrap();
                assert_no_restore_files(dir.path());
                assert_eq!(
                    finish_pending_restore(&target).unwrap(),
                    PendingRestore::None,
                    "{context}"
                );
                let kept = kept_databases(dir.path());
                match step {
                    RestoreStep::NewDatabaseChecked => {
                        assert_eq!(next_start, PendingRestore::None, "{context}");
                        assert!(kept.is_empty(), "{context}: {kept:?}");
                        assert_old_database_at(&target, old);
                        continue;
                    }
                    RestoreStep::MarkerRemoved => {
                        assert_eq!(next_start, PendingRestore::None, "{context}");
                    }
                    _ => {
                        let PendingRestore::Finished(report) = next_start else {
                            panic!("{context}: {next_start:?}");
                        };
                        let previous = (old != Old::Missing).then(|| kept[0].clone());
                        assert_eq!(report.previous_db_backup, previous, "{context}");
                    }
                }
                assert_eq!(kept.len(), 1, "{context}: {kept:?}");
                assert_eq!(titles(&target), ["from backup"], "{context}");
                assert_old_database_at(&kept[0], old);
            }
        }
    }

    #[test]
    fn a_full_disk_at_any_step_changes_nothing_or_is_no_error_305() {
        for old in ALL_OLD {
            for failing in ALL_STEPS {
                let context = format!("{old:?} database, disk full at {failing:?}");
                let dir = tempdir().unwrap();
                let target = dir.path().join("shale.db");
                let backup = dir.path().join("backup.db");
                write_backup_file(&backup, "from backup");
                write_old_database(&target, old);

                let result = restore_with(&backup, &target, &mut |step| {
                    if step == failing {
                        return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
                    }
                    Ok(())
                });
                assert_no_restore_files(dir.path());
                let kept = kept_databases(dir.path());
                if matches!(failing, RestoreStep::Exchanged | RestoreStep::MarkerRemoved) {
                    let report = result.unwrap_or_else(|err| panic!("{context}: {err}"));
                    assert_eq!(report.previous_db_backup.is_some(), old != Old::Missing);
                    assert_eq!(titles(&target), ["from backup"], "{context}");
                    assert_old_database_at(&kept[0], old);
                } else {
                    assert!(matches!(result, Err(StoreError::Io(_))), "{context}");
                    assert!(kept.is_empty(), "{context}: {kept:?}");
                    assert_eq!(
                        finish_pending_restore(&target).unwrap(),
                        PendingRestore::None
                    );
                    assert_old_database_at(&target, old);
                }
            }
        }
    }

    /// Runs a real backup and restore that may not write files larger than a few KiB.
    #[cfg(unix)]
    #[test]
    fn a_real_write_failure_leaves_the_database_and_no_copies_305() {
        let test_binary = std::env::current_exe().unwrap();
        let limited = "trap '' XFSZ; ulimit -f 16; exec \"$0\" \"$@\"";
        for mode in ["restore", "backup"] {
            let dir = tempdir().unwrap();
            let target = dir.path().join("shale.db");
            write_backup_file(&dir.path().join("backup.db"), "from backup");
            write_old_database(&target, Old::Healthy);

            let prefix = ["-c", limited, test_binary.to_str().unwrap()];
            let code = child("/bin/sh", &prefix, dir.path(), mode);
            assert_eq!(code, EXIT_FAILED, "{mode}");
            assert_no_restore_files(dir.path());
            assert!(
                !names(dir.path())
                    .iter()
                    .any(|name| name.starts_with(BACKUP_STAGING_PREFIX) || name == "new backup.db"),
                "{mode}"
            );
            assert_eq!(
                finish_pending_restore(&target).unwrap(),
                PendingRestore::None
            );
            assert_old_database_at(&target, Old::Healthy);
        }
    }

    #[test]
    fn restore_waits_while_the_database_is_in_use_305() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("shale.db");
        let backup = dir.path().join("backup.db");
        write_backup_file(&backup, "from backup");
        let running = open(&target);
        add_chat(&running, "before");

        let refused = restore_database_from_backup(&backup, &target);
        assert!(matches!(refused, Err(StoreError::InUse(_))), "{refused:?}");
        assert_no_restore_files(dir.path());
        assert!(kept_databases(dir.path()).is_empty());

        // The running app only prepares the restore and can go on.
        prepare_restore(&backup, &target).unwrap();
        add_chat(&running, "after");
        assert_eq!(
            finish_pending_restore(&target).unwrap(),
            PendingRestore::InUse
        );
        add_chat(&running, "after second start");
        drop(running);

        let finished = finish_pending_restore(&target).unwrap();
        let PendingRestore::Finished(report) = finished else {
            panic!("{finished:?}");
        };
        assert_eq!(report.source_backup, backup);
        assert_eq!(titles(&target), ["from backup"]);
        assert_eq!(
            titles(&report.previous_db_backup.unwrap()),
            ["after", "after second start", "before"]
        );
    }

    #[test]
    fn a_prepared_restore_can_be_replaced_and_cancelled_305() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("shale.db");
        let (first, second) = (dir.path().join("1.db"), dir.path().join("2.db"));
        write_backup_file(&first, "first");
        write_backup_file(&second, "second");
        write_old_database(&target, Old::Healthy);

        assert!(!cancel_pending_restore(&target).unwrap());
        prepare_restore(&first, &target).unwrap();
        assert!(cancel_pending_restore(&target).unwrap());
        assert_no_restore_files(dir.path());
        assert_eq!(
            finish_pending_restore(&target).unwrap(),
            PendingRestore::None
        );

        prepare_restore(&first, &target).unwrap();
        prepare_restore(&second, &target).unwrap();
        // Another database in the folder does not remove the copy as a leftover.
        assert_eq!(
            finish_pending_restore(&dir.path().join("other.db")).unwrap(),
            PendingRestore::None
        );
        assert!(matches!(
            finish_pending_restore(&target).unwrap(),
            PendingRestore::Finished(_)
        ));
        assert_eq!(titles(&target), ["second"]);
        assert_eq!(kept_databases(dir.path()).len(), 1);
    }

    #[test]
    fn a_prepared_copy_is_checked_again_before_use_305() {
        let newer = |staged: &Path| {
            Connection::open(staged)
                .unwrap()
                .execute(
                    "INSERT INTO schema_migrations (version, name, applied_at) VALUES (9999, 'x', 0)",
                    [],
                )
                .unwrap();
        };
        let damage = |staged: &Path| std::fs::write(staged, DAMAGED_MAIN).unwrap();
        let delete = |staged: &Path| std::fs::remove_file(staged).unwrap();
        type Change<'a> = &'a dyn Fn(&Path);
        let cases: [(Change<'_>, &str); 3] =
            [(&newer, "newer"), (&damage, "header"), (&delete, "missing")];
        for (change, expected) in cases {
            let dir = tempdir().unwrap();
            let target = dir.path().join("shale.db");
            let backup = dir.path().join("backup.db");
            write_backup_file(&backup, "from backup");
            write_old_database(&target, Old::Healthy);
            prepare_restore(&backup, &target).unwrap();
            let marker = LockedMarker::open(&target).unwrap().unwrap();
            change(&marker.content.staged_path(&target));
            drop(marker);

            let result = finish_pending_restore(&target).unwrap();
            let PendingRestore::Abandoned { reason } = &result else {
                panic!("{result:?}");
            };
            assert!(reason.contains(expected), "{reason}");
            assert_no_restore_files(dir.path());
            assert_old_database_at(&target, Old::Healthy);
        }
    }

    #[test]
    fn a_marker_cannot_name_files_elsewhere_305() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("shale.db");
        write_old_database(&target, Old::Healthy);
        let marker = |staging_dir: &str, kept_suffix: &str, version: u32| {
            serde_json::json!({
                "version": version, "staging_dir": staging_dir, "kept_suffix": kept_suffix,
                "replaces_database": true, "source_backup": "b", "bytes": 1, "schema_version": 1,
            })
            .to_string()
        };
        for content in [
            marker(".shale.db.restore-x/../../y", ".pre-restore.x", 1),
            marker("documents", ".pre-restore.x", 1),
            marker(".shale.db.restore-x.d", "/../y", 1),
            marker(".shale.db.restore-x.d", ".pre-restore.x", 2),
            "not json".to_owned(),
        ] {
            std::fs::write(Marker::path(&target), &content).unwrap();
            assert!(finish_pending_restore(&target).is_err(), "{content}");
        }
        // Only the name was reserved before a stop.
        std::fs::write(Marker::path(&target), "").unwrap();
        assert_eq!(
            finish_pending_restore(&target).unwrap(),
            PendingRestore::None
        );
        assert_old_database_at(&target, Old::Healthy);
    }

    /// The way without hard links, and an old database that changed after a stop.
    #[test]
    fn a_kept_copy_is_recognised_until_the_database_changes_305() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("shale.db");
        let kept = sidecar_path(&target, ".pre-restore.x");
        write_old_database(&target, Old::Healthy);
        for suffix in ["-wal", ""] {
            copy_with_final_name(&sidecar_path(&target, suffix), &sidecar_path(&kept, suffix))
                .unwrap();
        }
        assert!(is_already_kept(&target, &kept).unwrap());
        add_chat(&open(&target), "later");
        assert!(!is_already_kept(&target, &kept).unwrap());

        undo_keep(&target, &kept).unwrap();
        assert!(kept.exists(), "a copy with other contents must stay");
        assert_eq!(titles(&target), ["in main file", "later", "only in wal"]);
    }

    #[test]
    fn copies_of_a_stopped_process_are_removed_305() {
        let dir = tempdir().unwrap();
        let in_use = StagingDir::create(dir.path(), BACKUP_STAGING_PREFIX).unwrap();
        let mut abandoned = StagingDir::create(dir.path(), BACKUP_STAGING_PREFIX).unwrap();
        abandoned.keep = true;
        let abandoned_path = abandoned.path.clone();
        std::fs::write(abandoned_path.join("backup.db"), "chats").unwrap();
        drop(abandoned);
        let unrelated = dir.path().join(".shale-backup-of-mine.d");
        std::fs::create_dir(&unrelated).unwrap();

        write_backup_file(&dir.path().join("backup.db"), "x");
        assert!(!abandoned_path.exists());
        assert!(in_use.path.exists());
        assert!(unrelated.exists());
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_readonly_nofollow_rejects_fifo_without_blocking() {
        let dir = tempdir().unwrap();
        let fifo_path = dir.path().join("backup.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed with {status}");

        let err = open_regular_readonly_nofollow(&fifo_path).unwrap_err();
        assert!(
            matches!(err, StoreError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "expected InvalidInput for FIFO, got {err:?}"
        );
    }
}
