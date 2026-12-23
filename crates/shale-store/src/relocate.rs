//! Default database location and the one-time move away from the old one.
//!
//! Shale used to keep its database in the platform's *roaming* data directory.
//! On Windows that is `%APPDATA%`, which roaming profiles copy to a server and
//! folder redirection can place on a network share, where SQLite's WAL mode is
//! unsafe. The database now lives in the *local* data directory
//! (`%LOCALAPPDATA%`). The two directories are identical on macOS and Linux, so
//! nothing moves there.
//!
//! The move is built so that a complete copy of the data exists at every step:
//!
//! 1. The old database is opened with an exclusive lock, its WAL is folded into
//!    the main file, and it is switched to a rollback journal, so no `-wal` or
//!    `-shm` sidecar remains. This fails if another process has it open.
//! 2. The remaining single file is renamed, which is atomic within a volume.
//! 3. Across volumes, it is copied to a staging file, synced, compared byte for
//!    byte, renamed into place, and only then is the old file deleted.
//!
//! A database that already holds data at the new location is never overwritten.
//! Everything here takes explicit paths, so the logic runs on every platform.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::db::{SQLITE_SIDECAR_SUFFIXES, ensure_private_dir, reject_symlink_or_non_file};
use crate::db::{default_db_path, legacy_default_db_path, sidecar_path};
use crate::error::{StoreError, StoreResult};

/// How long to wait for another process to release the old database.
const LEGACY_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// Suffix of the partial file written while copying across volumes.
const STAGING_SUFFIX: &str = ".relocating";

/// What happened to a database at the old default location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultDatabaseStatus {
    /// There was nothing to move.
    Current,
    /// The old database was moved from `from` to the new location.
    Moved { from: PathBuf },
    /// Both locations hold different data. The new location is used and the old
    /// database is left untouched.
    LegacyKept { legacy: PathBuf },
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

/// Moves a database left at the old default location, then returns the path to
/// open. Returns `None` when the platform exposes no per-user data directory.
///
/// Performs blocking file I/O and must run before the database is opened.
#[must_use]
pub fn prepare_default_database() -> Option<DefaultDatabase> {
    let target = default_db_path()?;
    Some(prepare_database_at(
        &target,
        legacy_default_db_path().as_deref(),
    ))
}

/// [`prepare_default_database`] for explicit locations.
#[must_use]
pub fn prepare_database_at(target: &Path, legacy: Option<&Path>) -> DefaultDatabase {
    prepare_with_rename(target, legacy, |from, to| std::fs::rename(from, to))
}

fn prepare_with_rename(
    target: &Path,
    legacy: Option<&Path>,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> DefaultDatabase {
    let at_target = |status| DefaultDatabase {
        path: target.to_path_buf(),
        status,
    };
    let Some(legacy) = legacy.filter(|legacy| *legacy != target) else {
        return at_target(DefaultDatabaseStatus::Current);
    };

    let err = match relocate(legacy, target, rename) {
        Ok(status) => return at_target(status),
        Err(err) => err,
    };
    tracing::warn!(
        legacy = %legacy.display(),
        target = %target.display(),
        error = %err,
        "could not move the database to the local data directory"
    );

    // Another instance may have finished the move while this one was waiting.
    // Opening the old path would then create an empty database there. If the
    // target cannot be inspected, open it anyway so that the error is reported.
    if holds_data(target).unwrap_or(true) || matches!(holds_data(legacy), Ok(false)) {
        return at_target(DefaultDatabaseStatus::Current);
    }
    DefaultDatabase {
        path: legacy.to_path_buf(),
        status: DefaultDatabaseStatus::MoveFailed {
            reason: err.to_string(),
        },
    }
}

fn relocate(
    legacy: &Path,
    target: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> StoreResult<DefaultDatabaseStatus> {
    if holds_data(target)? {
        return Ok(resolve_two_databases(legacy, target));
    }
    if !holds_data(legacy)? {
        return Ok(DefaultDatabaseStatus::Current);
    }

    reject_symlink_or_non_file(legacy)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(legacy, suffix))?;
    }
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }

    fold_into_single_file(legacy)?;
    set_aside_orphaned_sidecars(target)?;

    match rename(legacy, target) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            move_across_volumes(legacy, target)?;
        }
        Err(err) => return Err(err.into()),
    }

    // Succeeds only when nothing else, such as a quarantined backup, is left.
    if let Some(parent) = legacy.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    tracing::info!(
        from = %legacy.display(),
        to = %target.display(),
        "moved the database to the local data directory"
    );
    Ok(DefaultDatabaseStatus::Moved {
        from: legacy.to_path_buf(),
    })
}

/// Handles data at both locations. The target always wins.
///
/// A cross-volume move that stopped just before deleting its source leaves two
/// identical files, because the target has not been opened since. Only that
/// case removes the old file; any difference leaves both untouched.
fn resolve_two_databases(legacy: &Path, target: &Path) -> DefaultDatabaseStatus {
    match holds_data(legacy) {
        Ok(false) => return DefaultDatabaseStatus::Current,
        Ok(true) => {}
        Err(err) => {
            tracing::warn!(legacy = %legacy.display(), error = %err, "could not inspect the old database");
            return DefaultDatabaseStatus::Current;
        }
    }
    match (legacy.canonicalize(), target.canonicalize()) {
        // The directories are linked to each other, so this is one database.
        (Ok(a), Ok(b)) if a == b => return DefaultDatabaseStatus::Current,
        (Ok(_), Ok(_)) => match remove_if_identical(legacy, target) {
            Ok(true) => {
                tracing::info!(legacy = %legacy.display(), "finished an interrupted database move");
                return DefaultDatabaseStatus::Current;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(legacy = %legacy.display(), error = %err, "could not compare the old database");
            }
        },
        _ => {}
    }
    tracing::warn!(
        legacy = %legacy.display(),
        target = %target.display(),
        "databases exist at the old and the new location; using the new one"
    );
    DefaultDatabaseStatus::LegacyKept {
        legacy: legacy.to_path_buf(),
    }
}

fn file_len(path: &Path) -> StoreResult<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Whether a non-empty database exists at `path`.
///
/// SQLite creates a zero-byte main file first, and a new database can keep all
/// of its content in the WAL. A sidecar with no main file is not a database.
fn holds_data(path: &Path) -> StoreResult<bool> {
    match file_len(path)? {
        None => Ok(false),
        Some(0) => has_pending_journal(path),
        Some(_) => Ok(true),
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
    // Without SQLITE_OPEN_CREATE, a file that another instance has just moved
    // away is an error instead of a new empty database.
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(LEGACY_LOCK_TIMEOUT)?;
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

/// Renames sidecars that have no database beside them. SQLite would otherwise
/// replay a leftover `-wal` into the database that is about to arrive.
fn set_aside_orphaned_sidecars(target: &Path) -> StoreResult<()> {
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
/// remove the file while it still holds the handle.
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

/// Copies `legacy` to `target` and deletes `legacy` once the copy is durable.
fn move_across_volumes(legacy: &Path, target: &Path) -> StoreResult<()> {
    let mut source = open_guarded(legacy)?;
    // Another process can have reopened the database after it was folded.
    if has_pending_journal(legacy)? {
        return Err(not_exclusive(legacy));
    }

    let staging = sidecar_path(target, STAGING_SUFFIX);
    // A partial copy from an interrupted move. The source is still complete.
    match std::fs::remove_file(&staging) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }

    let published = copy_and_verify(&mut source, &staging)
        .and_then(|()| Ok(std::fs::rename(&staging, target)?));
    if let Err(err) = published {
        let _ = std::fs::remove_file(&staging);
        return Err(err);
    }
    sync_published(target)?;

    // The target is complete from here on, so a failure only leaves a spare.
    if let Err(err) = std::fs::remove_file(legacy) {
        tracing::warn!(legacy = %legacy.display(), error = %err, "could not delete the old database after copying it");
    }
    Ok(())
}

fn copy_and_verify(source: &mut File, staging: &Path) -> StoreResult<()> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut copy = options.open(staging)?;
    io::copy(source, &mut copy)?;
    copy.sync_all()?;
    if !same_contents(source, &mut copy)? {
        return Err(StoreError::Io(io::Error::other(
            "the copied database does not match the original",
        )));
    }
    Ok(())
}

/// Makes the rename itself durable before the only other copy is deleted.
fn sync_published(target: &Path) -> io::Result<()> {
    OpenOptions::new().write(true).open(target)?.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn remove_if_identical(legacy: &Path, target: &Path) -> StoreResult<bool> {
    if has_pending_journal(legacy)? || has_pending_journal(target)? {
        return Ok(false);
    }
    // Checked before opening so that two real databases cost no file handles.
    if file_len(legacy)? != file_len(target)? {
        return Ok(false);
    }
    let mut source = open_guarded(legacy)?;
    if !same_contents(&mut source, &mut File::open(target)?)? {
        return Ok(false);
    }
    // The interrupted move may not have reached its own sync.
    sync_published(target)?;
    std::fs::remove_file(legacy)?;
    Ok(true)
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

    use shale_core::Conversation;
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
            let legacy = dir.path().join("Roaming").join("shale").join("shale.db");
            let target = dir.path().join("Local").join("shale").join("shale.db");
            Self {
                _dir: dir,
                legacy,
                target,
            }
        }

        fn prepare(&self) -> DefaultDatabase {
            prepare_database_at(&self.target, Some(&self.legacy))
        }

        fn prepare_across_volumes(&self) -> DefaultDatabase {
            prepare_with_rename(&self.target, Some(&self.legacy), |_, _| {
                Err(io::ErrorKind::CrossesDevices.into())
            })
        }

        fn moved(&self) -> DefaultDatabase {
            DefaultDatabase {
                path: self.target.clone(),
                status: DefaultDatabaseStatus::Moved {
                    from: self.legacy.clone(),
                },
            }
        }

        fn kept(&self) -> DefaultDatabase {
            DefaultDatabase {
                path: self.target.clone(),
                status: DefaultDatabaseStatus::LegacyKept {
                    legacy: self.legacy.clone(),
                },
            }
        }
    }

    fn open(path: &Path) -> Store {
        Store::open(path, Arc::new(MemorySecretStore::new())).unwrap()
    }

    fn write_chat(path: &Path, title: &str) {
        open(path)
            .create_conversation(&Conversation::new(title))
            .unwrap();
    }

    fn titles(path: &Path) -> Vec<String> {
        let store = open(path);
        let conversations = store.list_conversations().unwrap();
        conversations.into_iter().map(|c| c.title).collect()
    }

    /// Reproduces a crash: the newest chat exists only in the `-wal` file.
    fn write_uncheckpointed_chat(path: &Path, title: &str) {
        let scratch = tempdir().unwrap();
        let live = scratch.path().join("live.db");
        let store = open(&live);
        crate::checkpoint_store_wal(&store).unwrap();
        store
            .create_conversation(&Conversation::new(title))
            .unwrap();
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

        assert_eq!(profile.prepare_across_volumes(), profile.moved());
        assert_no_files_at(&profile.legacy);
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

        assert_eq!(
            profile.prepare(),
            DefaultDatabase {
                path: profile.target.clone(),
                status: DefaultDatabaseStatus::Current,
            }
        );
        assert_no_files_at(&profile.legacy);
        assert_eq!(titles(&profile.target), ["copied"]);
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
        write_uncheckpointed_chat(&profile.legacy, "in the wal");
        std::fs::create_dir_all(profile.target.parent().unwrap()).unwrap();
        std::fs::copy(&profile.legacy, &profile.target).unwrap();

        assert_eq!(profile.prepare(), profile.kept());
        assert_eq!(titles(&profile.legacy), ["in the wal"]);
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
    fn failed_rename_keeps_the_old_database_usable() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "safe");

        let prepared = prepare_with_rename(&profile.target, Some(&profile.legacy), |_, _| {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(prepared.path, profile.legacy);
        assert_eq!(titles(&profile.legacy), ["safe"]);
    }

    #[test]
    fn uses_target_when_another_instance_finished_the_move_first() {
        let profile = Profile::new();
        write_chat(&profile.legacy, "raced");

        let prepared = prepare_with_rename(&profile.target, Some(&profile.legacy), |from, to| {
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
        let current = DefaultDatabase {
            path: profile.target.clone(),
            status: DefaultDatabaseStatus::Current,
        };
        assert_eq!(profile.prepare(), current);
        assert_eq!(prepare_database_at(&profile.target, None), current);
        assert!(!profile.target.parent().unwrap().exists());

        write_chat(&profile.target, "same");
        assert_eq!(
            prepare_database_at(&profile.target, Some(&profile.target)),
            current
        );
        assert_eq!(titles(&profile.target), ["same"]);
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
