//! Connection management: opening, pragmas, migrations, and first-run seeding.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use shale_core::{FileIdentity, SavePermission, SecretStore};

use crate::error::{StoreError, StoreResult};
use crate::integrity::IntegrityCheckCancel;
use crate::knowledge::VectorMemory;
use crate::migrations;
use crate::profile::{ProfileStorage, profile_storage};

/// SQLite sidecar suffixes that may exist alongside the main database file.
pub(crate) const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Returns the platform-specific `O_NOFOLLOW` open flag on Unix targets so
/// `OpenOptionsExt::custom_flags` rejects trailing symlinks atomically in the
/// kernel without needing an external FFI crate.
#[cfg(unix)]
pub const fn o_nofollow_flag() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0o100_000
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        ))
    ))]
    {
        0o400_000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        0
    }
}

/// Returns the platform-specific `O_NONBLOCK` open flag on Unix targets so
/// `OpenOptionsExt::custom_flags` opens a swapped-in FIFO without blocking in
/// `open(2)` before post-open `fstat` rejects non-regular files.
#[cfg(unix)]
pub const fn o_nonblock_flag() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0004
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6"
        )
    ))]
    {
        0x0080
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        0x4000
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    {
        0o4000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        0
    }
}

pub(crate) fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn reject_symlink_or_non_file(path: &Path) -> StoreResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open symlink path: {}", path.display()),
        ))),
        Ok(meta) if !meta.file_type().is_file() => Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open non-regular file: {}", path.display()),
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StoreError::Io(e)),
    }
}

/// Opens `path` as a regular file for reading without following symbolic links,
/// verifying the opened file descriptor's type and identity.
///
/// On Unix, opens with [`o_nofollow_flag`] (`O_NOFOLLOW`) and
/// [`o_nonblock_flag`] (`O_NONBLOCK`) so trailing symlinks fail atomically in
/// the kernel and a FIFO swapped in between `symlink_metadata` and `open`
/// returns immediately instead of blocking in `open(2)` before post-open
/// `fstat` rejects it, then checks that the opened descriptor's `(dev, ino)`
/// matches the pre-open `symlink_metadata`.
/// On Windows, opens non-reparse files with `FILE_FLAG_OPEN_REPARSE_POINT` so a
/// symlink or junction swapped in at open time is caught on the opened handle.
///
/// When `expected` is `Some`, verifies that the opened descriptor's
/// [`FileIdentity`] (including `(dev, ino)` on Unix and
/// `(volume_serial_number, file_index)` on Windows) matches `expected`.
pub fn open_regular_file_nofollow(
    path: &Path,
    expected: Option<&FileIdentity>,
) -> std::io::Result<(std::fs::File, FileIdentity)> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open symbolic link: {}", path.display()),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open non-regular file: {}", path.display()),
        ));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(o_nofollow_flag() | o_nonblock_flag());
    }
    #[cfg(windows)]
    let pre_open_is_reparse = {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let is_reparse = (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
        if !is_reparse {
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        is_reparse
    };

    let file = opts.open(path)?;
    let file_meta = file.metadata()?;
    if file_meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open symbolic link: {}", path.display()),
        ));
    }
    if !file_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open non-regular file: {}", path.display()),
        ));
    }

    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt as _;
        if meta.dev() != file_meta.dev() || meta.ino() != file_meta.ino() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("file changed while opening: {}", path.display()),
            ));
        }
        Some((file_meta.dev(), file_meta.ino()))
    };
    #[cfg(windows)]
    let file_id = {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if !pre_open_is_reparse && (file_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to open symbolic link: {}", path.display()),
            ));
        }
        winapi_util::file::information(&file)
            .ok()
            .map(|info| (info.volume_serial_number(), info.file_index()))
    };
    #[cfg(not(any(unix, windows)))]
    let file_id = None;

    let identity = FileIdentity {
        file_id,
        size: file_meta.len(),
        modified: file_meta.modified().ok(),
    };
    if let Some(expected) = expected
        && identity != *expected
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "file changed after inspection; open it again: {}",
                path.display()
            ),
        ));
    }
    Ok((file, identity))
}

/// Whether `dir` is Shale's own data directory, the parent of
/// [`default_db_path`], rather than a directory chosen with `--db`.
#[cfg(any(unix, windows))]
fn is_app_data_dir(dir: &Path) -> bool {
    default_db_path().is_some_and(|default_path| default_path.parent() == Some(dir))
}

/// Ensures the database directory `dir` exists and is not a symlink.
///
/// On Unix, a directory created here and Shale's own data directory are made
/// owner-only (`0o700`). On Windows, they receive a protected owner-only DACL
/// (`current user + SYSTEM`). Any other existing directory belongs to the user
/// (for example `$HOME` or a group-shared folder), so its permissions are left
/// alone and the owner-only permissions of the database files keep their
/// contents private.
pub(crate) fn ensure_private_dir(dir: &Path) -> StoreResult<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to use symlinked database directory: {}",
                        dir.display()
                    ),
                )));
            }
            if !meta.is_dir() {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("database parent path is not a directory: {}", dir.display()),
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode();
                // Do not chmod shared sticky directories such as /tmp.
                if mode & 0o1000 == 0 && (mode & 0o777) != 0o700 && is_app_data_dir(dir) {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            #[cfg(windows)]
            {
                if is_app_data_dir(dir) {
                    crate::windows_acl::harden_private_dir(dir)?;
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            #[cfg(windows)]
            {
                crate::windows_acl::create_private_dir_all(dir)?;
            }
            #[cfg(not(any(unix, windows)))]
            {
                std::fs::create_dir_all(dir)?;
            }
            Ok(())
        }
        Err(e) => Err(StoreError::Io(e)),
    }
}

#[cfg(unix)]
fn prepare_private_db_file(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    // Atomically pre-create a brand-new database file with O_CREAT | O_EXCL |
    // O_NOFOLLOW and 0o600 so there is never a world-readable creation window
    // and symlinks are rejected in the kernel. When the file already exists we
    // must not open() and close() it (or any WAL/SHM sidecar), because Unix
    // close(2) drops all POSIX fcntl locks held by other SQLite connections in
    // this process on the same inode.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(o_nofollow_flag())
        .open(path)
    {
        Ok(file) => {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            drop(file);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(StoreError::Io(e)),
    }

    tighten_db_and_sidecar_permissions(path)
}

#[cfg(windows)]
fn prepare_private_db_file(path: &Path) -> StoreResult<()> {
    reject_symlink_or_non_file(path)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(path, suffix))?;
    }

    // Atomically pre-create a brand-new database file with a protected
    // owner-only DACL so it never inherits broad parent permissions.
    match crate::windows_acl::create_new_private_file(path, false) {
        Ok(file) => drop(file),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(StoreError::Io(e)),
    }

    tighten_db_and_sidecar_permissions(path)
}

#[cfg(any(unix, windows))]
fn tighten_db_and_sidecar_permissions(path: &Path) -> StoreResult<()> {
    // On Unix, use symlink_metadata + set_permissions (chmod) rather than
    // open/close so we do not disturb POSIX fcntl locks held by the live SQLite
    // connection. On Windows, SetSecurityInfo on a WRITE_DAC handle does not
    // conflict with SQLite's LockFileEx locks or share mode.
    let mut candidates = Vec::with_capacity(1 + SQLITE_SIDECAR_SUFFIXES.len());
    candidates.push(path.to_path_buf());
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        candidates.push(sidecar_path(path, suffix));
    }
    for candidate in candidates {
        let is_sidecar = candidate != path;
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to use symlink path: {}", candidate.display()),
                )));
            }
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to use non-regular file: {}", candidate.display()),
                )));
            }
            Ok(_meta) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (_meta.permissions().mode() & 0o777) != 0o600 {
                        match std::fs::set_permissions(
                            &candidate,
                            std::fs::Permissions::from_mode(0o600),
                        ) {
                            Ok(()) => {}
                            Err(e) if is_sidecar && e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => return Err(StoreError::Io(e)),
                        }
                    }
                }
                #[cfg(windows)]
                {
                    match crate::windows_acl::harden_private_file(&candidate) {
                        Ok(()) => {}
                        Err(e) if is_sidecar && e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(StoreError::Io(e)),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
    }
    Ok(())
}

/// Writes `contents` to `path` with owner-only permissions (`0o600` on Unix,
/// protected owner-only DACL on Windows), refusing to follow or overwrite
/// symbolic links.
pub fn write_private_file(path: impl AsRef<Path>, contents: &[u8]) -> StoreResult<()> {
    let path = path.as_ref();
    reject_symlink_or_non_file(path)?;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match std::fs::symlink_metadata(parent) {
            Ok(_) => {}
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
            }
            Err(e) => return Err(StoreError::Io(e)),
        }
    }

    #[cfg(windows)]
    let mut file = {
        let file = crate::windows_acl::open_or_create_private_file(path, false)?;
        file.set_len(0)?;
        file
    };
    #[cfg(not(windows))]
    let mut file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(o_nofollow_flag() | o_nonblock_flag());
        }
        let file = opts.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to write non-regular file: {}", path.display()),
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file
    };
    file.write_all(contents)?;
    file.flush()?;
    Ok(())
}

/// What [`write_permitted_file`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum PermittedWrite {
    /// The contents are now at this path.
    Written(PathBuf),
    /// Nothing was written. The path holds this file, which the user did not agree to replace.
    Taken(FileIdentity),
}

/// Looks which file exists at `path` right now, or returns `None` if there is nothing.
///
/// A symbolic link or non-regular file is an error, because Shale never writes over one.
pub(crate) fn identify_file(path: &Path) -> std::io::Result<Option<FileIdentity>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt as _;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(windows)]
    let file_id = {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        // Asks for no access to the contents, so this also works while another program has the
        // file open. If it fails, the size and the time of the last change still count.
        std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .and_then(|file| winapi_util::file::information(&file))
            .ok()
            .map(|info| (info.volume_serial_number(), info.file_index()))
    };
    #[cfg(not(any(unix, windows)))]
    let file_id = None;
    Ok(Some(FileIdentity {
        file_id,
        size: meta.len(),
        modified: meta.modified().ok(),
    }))
}

/// Returns what a save dialog that has just returned `path` allows.
///
/// Call this at once: a file that exists now is the one that the dialog asked about. A file that
/// appears later is not.
pub fn permission_for_existing_file(path: impl AsRef<Path>) -> SavePermission {
    match identify_file(path.as_ref()) {
        Ok(Some(existing)) => SavePermission::Replace(existing),
        // Without a clear answer, the save asks before it replaces anything.
        Ok(None) | Err(_) => SavePermission::CreateOnly,
    }
}

/// Held from the last look at a file until it is replaced, so that two Shale windows cannot both
/// see the old file and then replace each other's export.
static REPLACING_FILE: Mutex<()> = Mutex::new(());

/// Writes `contents` to a path that the user chose in a dialog, within what `permission` allows.
///
/// This is the only function that replaces a file the user chose, and it replaces exactly the
/// file that the user agreed to. If another file is there, or the same one has changed, it
/// writes nothing and returns [`PermittedWrite::Taken`]. A free name is claimed with a rename
/// that fails if a file appears at the last moment.
///
/// The contents go to a private sibling file (`0o600` on Unix) that is renamed when complete, so
/// nobody ever sees half a file. Symbolic links are refused.
///
/// Another program can still replace the file between the last look and the rename. No system
/// offers a rename that checks the file it replaces, so that moment cannot be closed.
pub fn write_permitted_file(
    path: impl AsRef<Path>,
    contents: &[u8],
    permission: &SavePermission,
) -> StoreResult<PermittedWrite> {
    write_permitted_file_with(path.as_ref(), permission, |file| {
        Ok(file.write_all(contents)?)
    })
}

/// Like [`write_permitted_file`], for contents that `write` produces piece by piece.
///
/// `write` runs at most once. If it fails, the unfinished file is deleted.
pub(crate) fn write_permitted_file_with(
    path: &Path,
    permission: &SavePermission,
    write: impl FnOnce(&mut std::fs::File) -> StoreResult<()>,
) -> StoreResult<PermittedWrite> {
    let may_replace = match permission {
        SavePermission::KeepBoth => {
            let tmp = write_private_temp_sibling(path, false, write)?;
            return persist_unique(tmp, path).map(PermittedWrite::Written);
        }
        SavePermission::Replace(agreed) => Some(agreed),
        SavePermission::CreateOnly => None,
    };
    // Usually spares writing a file that has to be thrown away. The look below decides.
    if let Some(existing) = identify_file(path)?
        && may_replace != Some(&existing)
    {
        return Ok(PermittedWrite::Taken(existing));
    }
    let mut tmp = write_private_temp_sibling(path, false, write)?;

    let _replacing = REPLACING_FILE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Looks again if a file appears between the look and the rename. More than one repeat means
    // that the name is blocked in a way that looking does not show.
    for _ in 0..3 {
        match identify_file(path)? {
            Some(existing) if may_replace == Some(&existing) => {
                tmp.persist(path)?;
                return Ok(PermittedWrite::Written(path.to_path_buf()));
            }
            Some(existing) => return Ok(PermittedWrite::Taken(existing)),
            None if tmp.persist_if_free(path)? => {
                return Ok(PermittedWrite::Written(path.to_path_buf()));
            }
            None => {}
        }
    }
    Err(StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("the file name is in use: {}", path.display()),
    )))
}

/// Highest number that [`write_private_file_unique`] tries before it gives up.
const MAX_NUMBERED_NAME: u32 = 9_999;

/// Longest file name, in bytes, that common file systems accept.
const MAX_FILE_NAME_BYTES: usize = 255;

/// Writes `contents` to a new private file (`0o600` on Unix) and never replaces an existing one.
///
/// If `path` is taken, tries `name (2).ext`, `name (3).ext` and so on. Returns the path
/// that was written. A symbolic link or non-regular file at `path` itself is an error.
///
/// The file gets its final name only when it is complete. The exception is where the system
/// refuses both the no-replace rename and its replacement, if any: there, an empty file
/// briefly holds the name. `persist_over_placeholder` lists these cases.
pub fn write_private_file_unique(path: impl AsRef<Path>, contents: &[u8]) -> StoreResult<PathBuf> {
    write_unique(path.as_ref(), contents, false)
}

/// Like [`write_private_file_unique`], but marks the file as downloaded content, so that
/// Windows and macOS warn before they run it. Use it for content that a model wrote.
///
/// Linux desktops have no such mark. A file system that cannot store the mark, such as exFAT
/// on Windows, does not fail the write.
pub fn write_untrusted_file_unique(
    path: impl AsRef<Path>,
    contents: &[u8],
) -> StoreResult<PathBuf> {
    write_unique(path.as_ref(), contents, true)
}

/// Sets `com.apple.quarantine` on the open file, as browsers do for downloads.
#[cfg(target_os = "macos")]
fn mark_as_downloaded(file: &std::fs::File, _path: &Path) -> std::io::Result<()> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    // Format: flags; time in hex; application; event id, which may be empty. The flags mean
    // "downloaded, and not yet approved by the user".
    let value = format!("0081;{seconds:08x};Shale;");
    rustix::fs::fsetxattr(
        file,
        "com.apple.quarantine",
        value.as_bytes(),
        rustix::fs::XattrFlags::empty(),
    )?;
    Ok(())
}

/// Writes the `Zone.Identifier` stream ("Mark of the Web") that browsers add to downloads.
#[cfg(windows)]
fn mark_as_downloaded(_file: &std::fs::File, path: &Path) -> std::io::Result<()> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    // Zone 3 is the Internet.
    std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n")
}

#[cfg(not(any(target_os = "macos", windows)))]
fn mark_as_downloaded(_file: &std::fs::File, _path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn write_unique(path: &Path, contents: &[u8], is_untrusted: bool) -> StoreResult<PathBuf> {
    let tmp = write_private_temp_sibling(path, is_untrusted, |file| Ok(file.write_all(contents)?))?;
    persist_unique(tmp, path)
}

/// Gives a finished temporary file the name `path`, or the next free numbered name.
fn persist_unique(mut tmp: TempFileGuard, path: &Path) -> StoreResult<PathBuf> {
    for number in 1..=MAX_NUMBERED_NAME {
        let candidate = if number == 1 {
            path.to_path_buf()
        } else {
            numbered_path(path, number)
        };
        if tmp.persist_if_free(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free file name left for {}", path.display()),
    )))
}

/// Returns `true` if creating `path` failed with `error` because something has that name.
///
/// Windows reports a folder with that name as "access denied", not as "already exists".
/// Without anything at `path`, "access denied" is a real permission problem.
pub(crate) fn is_name_taken(error: &std::io::Error, path: &Path) -> bool {
    match error.kind() {
        std::io::ErrorKind::AlreadyExists => true,
        std::io::ErrorKind::PermissionDenied => std::fs::symlink_metadata(path).is_ok(),
        _ => false,
    }
}

/// Returns `path` with ` (number)` before its extension, shortening the stem if the name
/// would otherwise be too long for the file system.
fn numbered_path(path: &Path, number: u32) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut suffix = format!(" ({number})");
    if let Some(extension) = path.extension() {
        suffix.push('.');
        suffix.push_str(&extension.to_string_lossy());
    }
    let stem_limit = MAX_FILE_NAME_BYTES.saturating_sub(suffix.len());
    let stem = &stem[..stem.floor_char_boundary(stem_limit)];
    path.with_file_name(format!("{stem}{suffix}"))
}

/// Deletes the file at `path` on drop while armed.
pub(crate) struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    /// Moves the file to `destination`, replacing a regular file there.
    pub(crate) fn persist(&mut self, destination: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.path, destination)?;
        self.armed = false;
        Ok(())
    }

    /// Moves the file to `destination` if that name is free. Returns `false` if it is taken.
    fn persist_if_free(&mut self, destination: &Path) -> std::io::Result<bool> {
        match self.persist_new(destination) {
            Ok(()) => Ok(true),
            Err(e) if is_name_taken(&e, destination) => Ok(false),
            // The systems report "not supported" with different errors, so every other error
            // leads to the second method. It fails too if the problem is real, and that ends
            // the export: only a taken name may count as one.
            Err(_) => self.persist_over_placeholder(destination),
        }
    }

    /// Moves the file to `destination` in one step that fails if the name is taken.
    ///
    /// Uses a no-replace rename. On Linux, `tempfile` tries a hard link where that is not
    /// supported. On macOS it does not, because macOS reports that with another error.
    pub(crate) fn persist_new(&mut self, destination: &Path) -> std::io::Result<()> {
        let mut tmp = tempfile::TempPath::try_from_path(&self.path)?;
        // This guard deletes the file. It must survive a taken name for the next attempt.
        tmp.disable_cleanup(true);
        tmp.persist_noclobber(destination).map_err(|e| e.error)?;
        self.armed = false;
        Ok(())
    }

    /// Like [`Self::persist_new`], for the cases where that does not work: on macOS a file
    /// system without a no-replace rename (exFAT, NFS), on Linux one that has no hard links
    /// either, and on Windows a temporary or final path that is too long for `tempfile`.
    ///
    /// Returns `false` if the name is taken. An error never means that: a folder can allow
    /// creating files but not renaming or deleting them, and then the placeholder itself
    /// stays and would look like a taken name.
    ///
    /// Claims the name with an exclusive create, so parallel exports cannot pick the same
    /// one, and then replaces that empty placeholder. Between these two steps a crash leaves
    /// the empty file behind, and a file that another program puts there is replaced.
    pub(crate) fn persist_over_placeholder(&mut self, destination: &Path) -> std::io::Result<bool> {
        #[cfg(windows)]
        let reserved = crate::windows_acl::create_new_private_file(destination, false);
        #[cfg(not(windows))]
        let reserved = {
            let mut reserve = std::fs::OpenOptions::new();
            reserve.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                reserve.mode(0o600);
            }
            reserve.open(destination)
        };
        match reserved {
            Ok(file) => drop(file),
            Err(e) if is_name_taken(&e, destination) => return Ok(false),
            Err(e) => return Err(e),
        }
        let mut placeholder = TempFileGuard {
            path: destination.to_path_buf(),
            armed: true,
        };
        std::fs::rename(&self.path, destination)?;
        placeholder.armed = false;
        self.armed = false;
        Ok(true)
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Writes a file that only the user can read, replacing one that is there. Readers see
/// either the old or the complete new file.
pub(crate) fn replace_private_file(path: &Path, contents: &[u8]) -> StoreResult<()> {
    let mut tmp = write_private_temp_sibling(path, false, |file| Ok(file.write_all(contents)?))?;
    // Again right before the rename, to reject symlink races.
    reject_symlink_or_non_file(path)?;
    Ok(tmp.persist(path)?)
}

/// Checks the export destination `path`, creates its folder if needed, and writes
/// the contents to a new private temporary file next to it, marked as downloaded content if
/// `is_untrusted` is set.
fn write_private_temp_sibling(
    path: &Path,
    is_untrusted: bool,
    write: impl FnOnce(&mut std::fs::File) -> StoreResult<()>,
) -> StoreResult<TempFileGuard> {
    let file_name = path.file_name().ok_or_else(|| {
        StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("export destination has no filename: {}", path.display()),
        ))
    })?;
    if file_name.is_empty() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "export destination filename must not be empty",
        )));
    }
    reject_symlink_or_non_file(path)?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if !meta.is_dir() && !meta.file_type().is_symlink() {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "export parent path is not a directory: {}",
                        parent.display()
                    ),
                )));
            }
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
        }
        Err(e) => return Err(StoreError::Io(e)),
    }

    remove_abandoned_temp_files(parent, SystemTime::now());

    let tmp_path = parent.join(temp_file_name(uuid::Uuid::now_v7()));
    let guard = TempFileGuard {
        path: tmp_path.clone(),
        armed: true,
    };

    #[cfg(windows)]
    let mut file = crate::windows_acl::create_new_private_file(&tmp_path, false)?;
    #[cfg(not(windows))]
    let mut file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(o_nofollow_flag());
        }
        let file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file
    };
    // Mark the temporary file, so that the final name never exists without the mark.
    if is_untrusted && let Err(error) = mark_as_downloaded(&file, &tmp_path) {
        tracing::warn!(%error, "could not mark the saved file as downloaded content");
    }
    write(&mut file)?;
    flush_or_fall_back(&file, file.sync_all())?;
    Ok(guard)
}

/// Name of the temporary file for an export.
fn temp_file_name(id: uuid::Uuid) -> String {
    format!(".shale-export-{id}.tmp")
}

/// Age at which a temporary file cannot belong to a running export any more.
const ABANDONED_TEMP_FILE_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Most folder entries that [`remove_abandoned_temp_files`] looks at, so that a huge folder on a
/// network drive does not delay an export.
const MAX_SCANNED_ENTRIES: usize = 10_000;

/// Deletes temporary files in `folder` that Shale left behind when it quit during an export.
///
/// Only touches regular files whose name is exactly one that [`temp_file_name`] generates. Both
/// the time in that name and the last change must be old, because another Shale process may be
/// writing to the same folder. Failures do not matter: the next export tries again.
fn remove_abandoned_temp_files(folder: &Path, now: SystemTime) {
    let is_old = |time: SystemTime| {
        now.duration_since(time)
            .is_ok_and(|age| age >= ABANDONED_TEMP_FILE_AGE)
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.take(MAX_SCANNED_ENTRIES).flatten() {
        let name = entry.file_name();
        let created = name
            .to_str()
            .and_then(|name| name.strip_prefix(".shale-export-")?.strip_suffix(".tmp"))
            .and_then(|id| uuid::Uuid::try_parse(id).ok())
            // A UUID can be spelled in several ways, but Shale only uses one.
            .filter(|id| name.to_str() == Some(temp_file_name(*id).as_str()))
            // Shale only makes version 7. Others can hold a date that `SystemTime` cannot.
            .filter(|id| id.get_version_num() == 7)
            .and_then(|id| id.get_timestamp())
            .and_then(|time| UNIX_EPOCH.checked_add(Duration::from_secs(time.to_unix().0)));
        if created.is_some_and(is_old)
            // Does not follow symbolic links.
            && entry.metadata().is_ok_and(|meta| {
                meta.is_file() && meta.modified().is_ok_and(is_old)
            })
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Passes on the result of [`std::fs::File::sync_all`], except where the file system does not
/// support that call.
///
/// On macOS, `sync_all` asks the drive itself to flush (`F_FULLFSYNC`). Network shares such as
/// SMB can reject that with `ENOTSUP`, and the standard library has no fallback, so this uses a
/// plain `fsync` there. Any other error means that the data may not be on disk.
#[cfg_attr(not(target_os = "macos"), expect(unused_variables))]
#[cfg_attr(
    target_os = "macos",
    expect(
        unsafe_code,
        reason = "the standard library has no plain `fsync` on macOS"
    )
)]
pub(crate) fn flush_or_fall_back(
    file: &std::fs::File,
    result: std::io::Result<()>,
) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd as _;
        const ENOTSUP: i32 = 45;
        unsafe extern "C" {
            fn fsync(fd: i32) -> i32;
        }
        if result
            .as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(ENOTSUP))
        {
            // SAFETY: `file` keeps the descriptor open during the call, and `fsync` takes no
            // pointers.
            return if unsafe { fsync(file.as_raw_fd()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            };
        }
    }
    result
}

/// Pragmas applied before `journal_mode = WAL` so transient lock contention
/// waits cleanly and first-run WAL creation avoids an unnecessary FULL fsync.
const PRE_WAL_PRAGMAS: &str = "PRAGMA busy_timeout = 5000;
PRAGMA synchronous = NORMAL;";

/// Non-journal pragmas applied after `journal_mode = WAL`.
///
/// `cache_size = -8000` bounds the primary writer connection's private page
/// cache to ~8 MiB, and `mmap_size = 0` keeps file-backed database pages in
/// the OS buffer cache rather than faulting duplicate per-connection `mmap`
/// mappings into process RSS across large multi-conversation profiles.
///
/// * `secure_delete = ON` overwrites deleted rows and freed pages with zeros.
///   `FAST` is not enough: it leaves old bytes in pages on the freelist.
/// * `journal_size_limit` (16 MiB) shrinks the `-wal` file on the first commit
///   after a checkpoint resets it. Without it the file keeps the size of the
///   largest transaction until exit.
const POST_WAL_PRAGMAS: &str = "PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;
PRAGMA journal_size_limit = 16777216;
PRAGMA cache_size = -8000;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 0;";

/// Number of read-only SQLite connections kept in the WAL read pool for
/// file-backed databases.
const READ_POOL_SIZE: usize = 4;

/// Pragmas applied to each read-only WAL pool connection.
///
/// `busy_timeout` is set first so concurrent opens/checkpoints wait cleanly;
/// `query_only = ON` enforces read-only semantics at the SQLite layer in
/// addition to `SQLITE_OPEN_READ_ONLY`. Each read connection caps its private
/// page cache to ~4 MiB and disables `mmap` so switching across dozens of
/// conversations does not pin duplicate file mappings or 64 MiB caches per
/// pool connection in process RSS.
/// `secure_delete` and `journal_size_limit` are absent because they only affect
/// writes.
const READ_ONLY_PRAGMAS: &str = "PRAGMA busy_timeout = 5000;
PRAGMA query_only = ON;
PRAGMA foreign_keys = ON;
PRAGMA cache_size = -4000;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 0;";

/// Selects incremental auto-vacuum for a database that has no pages yet, then
/// switches it to WAL.
///
/// SQLite only accepts a new `auto_vacuum` mode before the first page is
/// written, and switching to WAL writes that page, so the order matters. An
/// existing database is converted later by
/// [`crate::maintenance::StorageMaintenance`], because that needs a `VACUUM`.
fn enable_auto_vacuum_and_wal(conn: &Connection) -> rusqlite::Result<()> {
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    if page_count == 0 {
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
    }
    conn.execute_batch("PRAGMA journal_mode = WAL;")
}

/// Returns `true` when the current thread is actively polling a spawned future
/// on a multi-threaded Tokio async worker thread (where blocking calls such as
/// `std::thread::sleep` would stall the executor).
///
/// Returns `false` for:
/// - ordinary synchronous OS threads (`Handle::try_current().is_err()`),
/// - `tokio::task::spawn_blocking` pool threads (where `Handle::try_current()`
///   is active but Tokio leaves `EnterRuntime` unentered so blocking is legal),
/// - single-threaded `CurrentThread` runtimes and root `Runtime::block_on`
///   frames (`tokio::task::try_id().is_none()`).
#[cfg(debug_assertions)]
fn is_tokio_multithread_async_worker() -> bool {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return false;
    }
    if tokio::task::try_id().is_none() {
        return false;
    }
    // `tokio::task::spawn_blocking` also enters the runtime handle and assigns
    // a task id, but leaves Tokio's `EnterRuntime` flag unentered so
    // `handle.block_on` is permitted. On an async worker thread actively
    // polling a spawned future, `handle.block_on` refuses to nest.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle.block_on(std::future::ready(()));
    }))
    .is_err()
}

/// Asserts in debug builds that a synchronous SQLite initialization/retry path
/// is not invoked directly on a Tokio multi-threaded async worker thread.
///
/// # Blocking Invariant
/// `Store::open`, `apply_connection_pragmas`, and `migrations::run` perform
/// synchronous SQLite I/O and may execute bounded `std::thread::sleep` backoff
/// loops on transient `SQLITE_BUSY` / `SQLITE_LOCKED` contention. Callers
/// running inside a Tokio runtime MUST offload these operations to
/// `tokio::task::spawn_blocking` (or run them on a dedicated blocking thread
/// before starting the runtime).
pub(crate) fn assert_not_tokio_async_worker(context: &'static str) {
    #[cfg(debug_assertions)]
    debug_assert!(
        !is_tokio_multithread_async_worker(),
        "{context} must not be invoked on a Tokio multi-threaded async worker thread; \
         offload to tokio::task::spawn_blocking"
    );
    #[cfg(not(debug_assertions))]
    let _ = context;
}

/// Performs a bounded synchronous backoff sleep during SQLite busy/locked retry
/// loops while enforcing the blocking-thread invariant.
///
/// In debug builds, calling this from a Tokio multi-threaded async worker
/// thread triggers a `debug_assert!` failure. As defense-in-depth in release
/// builds, if a multi-threaded Tokio runtime handle is active, the sleep runs
/// inside [`tokio::task::block_in_place`] so a worker core is handed off
/// rather than stalled.
pub(crate) fn sleep_for_sqlite_retry(duration: std::time::Duration, context: &'static str) {
    assert_not_tokio_async_worker(context);
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(|| std::thread::sleep(duration));
    } else {
        std::thread::sleep(duration);
    }
}

/// Applies connection pragmas safely under concurrent first-run opens.
///
/// Sets `busy_timeout` and `synchronous = NORMAL` first, then retries
/// `PRAGMA journal_mode = WAL` on transient `SQLITE_BUSY` / `SQLITE_LOCKED`
/// errors (SQLite can return `SQLITE_BUSY` immediately without invoking the
/// busy handler when multiple connections simultaneously attempt a
/// `DELETE -> WAL` journal transition on a brand-new database file).
///
/// # Blocking Invariant
/// Must only be called on a synchronous thread or inside
/// `tokio::task::spawn_blocking` — never directly on a Tokio multi-threaded
/// async worker thread.
fn apply_connection_pragmas(conn: &Connection) -> StoreResult<()> {
    assert_not_tokio_async_worker("apply_connection_pragmas");
    conn.execute_batch(PRE_WAL_PRAGMAS)?;

    const MAX_WAL_RETRIES: usize = 100;
    for attempt in 0..MAX_WAL_RETRIES {
        match enable_auto_vacuum_and_wal(conn) {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && attempt + 1 < MAX_WAL_RETRIES =>
            {
                sleep_for_sqlite_retry(
                    std::time::Duration::from_millis(15),
                    "apply_connection_pragmas",
                );
            }
            Err(err) => return Err(err.into()),
        }
    }

    conn.execute_batch(POST_WAL_PRAGMAS)?;
    Ok(())
}

/// Controls whether SQLite may write WAL frames back into the main database file.
///
/// While `false`, neither the automatic checkpoint nor closing the last
/// connection touches the main file or deletes the `-wal`. A failed
/// [`Store::open`] therefore leaves a damaged database and its WAL as evidence
/// that recovery can still read.
fn set_checkpointing(conn: &Connection, enabled: bool) -> StoreResult<()> {
    // SQLite's compiled-in default for `wal_autocheckpoint`.
    const DEFAULT_AUTOCHECKPOINT_PAGES: i64 = 1000;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, !enabled)?;
    let pages = if enabled {
        DEFAULT_AUTOCHECKPOINT_PAGES
    } else {
        0
    };
    conn.query_row(&format!("PRAGMA wal_autocheckpoint = {pages}"), [], |_| {
        Ok(())
    })?;
    Ok(())
}

/// Fixed-capacity pool of read-only SQLite connections for concurrent WAL reads.
///
/// Connections are opened lazily on demand so cold startup never pays to open
/// and configure `READ_POOL_SIZE` read-only handles before the first UI frame.
/// Checkout scans slots `0..len` in order via `try_lock` so uncontended
/// sequential UI reads (e.g., switching conversations) reuse slot 0's warm
/// page cache instead of populating duplicate page caches across every
/// connection. When all open connections are busy (for example during a slow
/// FTS5 or vector scan), a concurrent read opens another slot without blocking,
/// falling back to a round-robin blocking `lock` only if every slot is busy.
struct ReadPoolSlot {
    conn: Option<Connection>,
    checked_data_version: Option<i64>,
}

struct ReadPool {
    path: PathBuf,
    slots: Vec<Mutex<ReadPoolSlot>>,
    open_count: AtomicUsize,
    next: AtomicUsize,
}

impl ReadPool {
    fn new(path: PathBuf, size: usize) -> Self {
        let count = size.max(1);
        let mut slots = Vec::with_capacity(count);
        for _ in 0..count {
            slots.push(Mutex::new(ReadPoolSlot {
                conn: None,
                checked_data_version: None,
            }));
        }
        Self {
            path,
            slots,
            open_count: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
        }
    }

    fn open_connection(&self) -> StoreResult<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.path, flags)?;
        conn.execute_batch(READ_ONLY_PRAGMAS)?;
        Ok(conn)
    }

    fn len(&self) -> usize {
        self.slots.len()
    }

    fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Relaxed)
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> StoreResult<T>) -> StoreResult<T> {
        self.with_slot_mut(|slot| {
            let conn = slot.conn.as_ref().ok_or(StoreError::LockPoisoned)?;
            f(conn)
        })
    }

    fn with_slot_mut<T>(
        &self,
        f: impl FnOnce(&mut ReadPoolSlot) -> StoreResult<T>,
    ) -> StoreResult<T> {
        // Pass 1: prefer an already-open uncontended connection so light read
        // workloads do not open unnecessary SQLite handles.
        // Pass 2: open a connection in an uncontended empty slot.
        for may_open in [false, true] {
            for slot in &self.slots {
                let mut guard = match slot.try_lock() {
                    Ok(guard) => guard,
                    Err(TryLockError::WouldBlock) => continue,
                    Err(TryLockError::Poisoned(poisoned)) => recover_connection(slot, poisoned)?,
                };
                if guard.conn.is_some() || may_open {
                    self.ensure_connection_in(&mut guard)?;
                    return f(&mut guard);
                }
            }
        }

        // Pass 3: all slots are busy; wait for one of them.
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let mut guard = lock_connection(&self.slots[idx])?;
        self.ensure_connection_in(&mut guard)?;
        f(&mut guard)
    }

    /// Opens the connection inside a locked slot if needed.
    fn ensure_connection_in(&self, slot: &mut ReadPoolSlot) -> StoreResult<()> {
        if slot.conn.is_none() {
            slot.conn = Some(self.open_connection()?);
            slot.checked_data_version = None;
            self.open_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn shrink_memory(&self) -> StoreResult<()> {
        for slot in &self.slots {
            shrink_connection_memory(slot)?;
        }
        Ok(())
    }
}

/// Counts one thread waiting for the writer connection until dropped.
///
/// Background compaction polls the count and aborts as soon as it is non-zero,
/// so a long `VACUUM` gives way to user writes.
pub(crate) struct WaitingWriter<'a>(&'a AtomicUsize);

impl<'a> WaitingWriter<'a> {
    pub(crate) fn register(waiting_writers: &'a AtomicUsize) -> Self {
        waiting_writers.fetch_add(1, Ordering::SeqCst);
        Self(waiting_writers)
    }
}

impl Drop for WaitingWriter<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Longest time [`MemoryMapPause::pause`] waits for busy connections.
const MEMORY_MAP_PAUSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Switches memory mapping off on the connections of a [`Store`] so that the
/// database file can be shortened, and restores it when dropped.
///
/// Windows cannot shorten a file while any connection has it mapped. SQLite
/// ignores that error, so the cut-off end would silently stay in the file. The
/// connections stay usable meanwhile and read without the mapping.
pub(crate) struct MemoryMapPause<'a> {
    store: &'a Store,
    cancel: &'a IntegrityCheckCancel,
    /// Mapping size to restore for each paused connection: the writer, then the
    /// slots of the read pool. A slot without a connection is not paused; the
    /// connection it opens later is not mapped.
    previous_sizes: Vec<Option<i64>>,
}

impl<'a> MemoryMapPause<'a> {
    /// Prepares a pause. Nothing changes until [`Self::pause`] is called.
    pub(crate) fn new(store: &'a Store, cancel: &'a IntegrityCheckCancel) -> Self {
        Self {
            store,
            cancel,
            previous_sizes: vec![None; 1 + store.read_pool_size()],
        }
    }

    /// Switches mapping off on every connection that is not paused yet.
    ///
    /// Skips a connection that stays busy. The caller has to check the size of
    /// the file in any case, because other processes can map it too.
    pub(crate) fn pause(&mut self) -> StoreResult<()> {
        let deadline = Instant::now() + MEMORY_MAP_PAUSE_TIMEOUT;
        let mut sizes = self.previous_sizes.iter_mut();
        if let Some(size) = sizes.next() {
            pause_memory_map(&self.store.conn, size, self.cancel, deadline)?;
        }
        for (slot, size) in self.store.read_slots().zip(sizes) {
            pause_memory_map(slot, size, self.cancel, deadline)?;
        }
        Ok(())
    }
}

impl Drop for MemoryMapPause<'_> {
    fn drop(&mut self) {
        let mut sizes = self.previous_sizes.iter();
        if let Some(size) = sizes.next() {
            restore_memory_map(&self.store.conn, *size, self.cancel);
        }
        for (slot, size) in self.store.read_slots().zip(sizes) {
            restore_memory_map(slot, *size, self.cancel);
        }
    }
}

fn pause_memory_map<C: ConnectionSlot>(
    connection: &Mutex<C>,
    previous_size: &mut Option<i64>,
    cancel: &IntegrityCheckCancel,
    deadline: Instant,
) -> StoreResult<()> {
    if previous_size.is_some() {
        return Ok(());
    }
    let guard = loop {
        match connection.try_lock() {
            Ok(guard) => break guard,
            Err(TryLockError::Poisoned(poisoned)) => {
                break recover_connection(connection, poisoned)?;
            }
            Err(TryLockError::WouldBlock)
                if cancel.is_cancelled() || Instant::now() >= deadline =>
            {
                return Ok(());
            }
            Err(TryLockError::WouldBlock) => {
                sleep_for_sqlite_retry(Duration::from_millis(5), "MemoryMapPause::pause")
            }
        }
    };
    if let Some(conn) = guard.connection() {
        *previous_size = Some(memory_map_size(conn)?);
        conn.execute_batch("PRAGMA mmap_size = 0;")?;
    }
    Ok(())
}

fn restore_memory_map<C: ConnectionSlot>(
    connection: &Mutex<C>,
    previous_size: Option<i64>,
    cancel: &IntegrityCheckCancel,
) {
    let Some(size) = previous_size.filter(|size| *size > 0) else {
        return;
    };
    // After cancellation the app is quitting, so do not wait for a connection
    // that will be closed anyway.
    let guard = if cancel.is_cancelled() {
        connection.try_lock().ok()
    } else {
        lock_connection(connection).ok()
    };
    if let Some(guard) = guard
        && let Some(conn) = guard.connection()
        && let Err(err) = conn.execute_batch(&format!("PRAGMA mmap_size = {size};"))
    {
        tracing::warn!(error = %err, "could not switch memory mapping back on");
    }
}

/// Returns the memory mapping limit of a connection in bytes (`0` if off).
fn memory_map_size(conn: &Connection) -> StoreResult<i64> {
    let size = conn
        .query_row("PRAGMA mmap_size", [], |row| row.get(0))
        .optional()?;
    Ok(size.unwrap_or(0))
}

/// A connection, or a read-pool slot whose connection may not be open yet.
trait ConnectionSlot {
    fn connection(&self) -> Option<&Connection>;
}

impl ConnectionSlot for Connection {
    fn connection(&self) -> Option<&Connection> {
        Some(self)
    }
}

impl ConnectionSlot for ReadPoolSlot {
    fn connection(&self) -> Option<&Connection> {
        self.conn.as_ref()
    }
}

fn lock_connection<C: ConnectionSlot>(connection: &Mutex<C>) -> StoreResult<MutexGuard<'_, C>> {
    connection
        .lock()
        .or_else(|poisoned| recover_connection(connection, poisoned))
}

/// Releases clean cached pages of a connection, unless it is busy.
fn shrink_connection_memory<C: ConnectionSlot>(connection: &Mutex<C>) -> StoreResult<()> {
    let guard = match connection.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Poisoned(poisoned)) => recover_connection(connection, poisoned)?,
    };
    if let Some(conn) = guard.connection() {
        conn.execute_batch("PRAGMA shrink_memory;")?;
    }
    Ok(())
}

/// Makes a connection usable again after a panic while it was locked.
///
/// SQLite itself is unaffected by the unwinding; the only state that can be left
/// behind is an open transaction, which is rolled back. Without this, one panic
/// would make every later database call fail until restart.
fn recover_connection<'a, C: ConnectionSlot>(
    connection: &'a Mutex<C>,
    poisoned: PoisonError<MutexGuard<'a, C>>,
) -> StoreResult<MutexGuard<'a, C>> {
    let guard = poisoned.into_inner();
    if let Some(conn) = guard.connection()
        && !conn.is_autocommit()
        && conn.execute_batch("ROLLBACK").is_err()
    {
        return Err(StoreError::LockPoisoned);
    }
    connection.clear_poison();
    Ok(guard)
}

/// Setting flag recording that built-in presets were seeded once.
pub(crate) const SEED_PRESETS_FLAG: &str = "seed.builtin_presets.v1";
/// Setting flag recording that default provider configs were seeded once.
pub(crate) const SEED_PROVIDERS_FLAG: &str = "seed.default_providers.v1";
/// Setting flag recording that built-in `/` prompt templates were seeded once.
pub(crate) const SEED_PROMPT_TEMPLATES_FLAG: &str = "seed.prompt_templates.v1";
/// Setting flag recording that the seeded "Local Private" text was corrected once.
pub(crate) const LOCAL_PRIVATE_TEXT_FLAG: &str = "seed.local_private_text.v2";
/// Name under which the built-in local preset ships.
const LOCAL_PRIVATE_PRESET_NAME: &str = "Local Private";
/// Setting that holds the saved `AppPreferences`, including the active system prompt.
pub(crate) use crate::sync::PREFERENCES_SETTING_KEY;
/// "Local Private" text seeded by earlier versions. It promised offline use, which
/// is wrong while web search is on.
const OLD_LOCAL_PRIVATE_DESCRIPTION: &str =
    "100% offline assistant running against a local Ollama model.";
const OLD_LOCAL_PRIVATE_PROMPT: &str = "You are a fast, private, local assistant running completely offline. Keep answers concise, practical, and directly actionable.";

/// Handle to the local Shale database.
///
/// `Store` is `Send + Sync`: writes serialize through a single writer
/// `Mutex<Connection>`, while file-backed databases also maintain a small pool
/// of read-only WAL connections so concurrent reads (search, tree loads,
/// sidebar listings, knowledge queries, cost summaries) never block behind
/// active writes or stall streaming checkpoints. In-memory (`:memory:`) stores
/// fall back cleanly to the primary connection for all queries.
/// Every method is synchronous and must not be called from a UI thread.
pub struct Store {
    conn: Mutex<Connection>,
    waiting_writers: Arc<AtomicUsize>,
    read_pool: Option<ReadPool>,
    secrets: Arc<dyn SecretStore>,
    /// Serializes changes to MCP servers, which span SQLite and the secret store.
    /// Always taken before `conn`, and the only lock of this type that may be
    /// held while the OS keychain waits for the user.
    pub(crate) mcp_change_lock: Mutex<()>,
    path: Option<PathBuf>,
    load_tree_calls: AtomicU64,
    pub(crate) knowledge_vectors: VectorMemory,
    /// State of the database in which sync last found nothing to send.
    synced_state: Mutex<Option<DatabaseState>>,
    /// Last `PRAGMA data_version` verified on the writer connection against `schema_migrations`.
    /// Only accessed while holding `conn`.
    writer_data_version: AtomicI64,
    /// Latched schema version when another process migrates the DB above `latest_version()` (`0` = healthy).
    schema_changed_underneath: AtomicI64,
}

fn read_data_version(conn: &Connection) -> StoreResult<i64> {
    Ok(conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

/// Changes with every write to the database: rows written through the primary
/// connection, and SQLite's counter of commits by any other connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DatabaseState {
    own_changes: u64,
    data_version: i64,
}

impl DatabaseState {
    fn from_data_version(conn: &Connection, data_version: i64) -> Self {
        Self {
            own_changes: conn.total_changes(),
            data_version,
        }
    }

    fn read(conn: &Connection) -> StoreResult<Self> {
        Ok(Self::from_data_version(conn, read_data_version(conn)?))
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("read_pool_size", &self.read_pool_size())
            .finish()
    }
}

/// Where an earlier start may have left the default database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormerLocation {
    /// The platform has a single default location.
    None,
    /// The other default location.
    At(PathBuf),
    /// Another location exists, but the system did not say where it is, for
    /// example because `%APPDATA%` is on a server that cannot be reached.
    Unresolved { location: String },
}

/// Returns the default database location (`<local data dir>/shale/shale.db`).
///
/// On Windows this is `%LOCALAPPDATA%\shale\shale.db`, because `%APPDATA%` can
/// be redirected to a network share, where WAL mode is unsafe. If the user has a
/// roaming, mandatory or temporary profile, it is `%APPDATA%\shale\shale.db`
/// instead: Windows can delete the local directory of such a profile at
/// sign-out, which would destroy the only copy of the history.
///
/// Returns `None` when the platform exposes no per-user data directory.
#[must_use]
pub fn default_db_path() -> Option<PathBuf> {
    default_database_locations()
        .ok()
        .flatten()
        .map(|(path, _)| path)
}

/// Returns [`default_db_path`] and the location that another version, or the same
/// version under another kind of profile, uses by default.
///
/// Fails when Windows does not name the directory that should hold the database.
pub(crate) fn default_database_locations() -> StoreResult<Option<(PathBuf, FormerLocation)>> {
    let (local, roaming) = (dirs::data_local_dir(), dirs::data_dir());
    if cfg!(windows) {
        windows_database_locations(local, roaming, profile_storage()).map(Some)
    } else {
        Ok(local.map(|dir| (database_in(&dir), FormerLocation::None)))
    }
}

fn database_in(data_dir: &Path) -> PathBuf {
    data_dir.join("shale").join("shale.db")
}

fn windows_database_locations(
    local: Option<PathBuf>,
    roaming: Option<PathBuf>,
    profile: ProfileStorage,
) -> StoreResult<(PathBuf, FormerLocation)> {
    let local = (local, "%LOCALAPPDATA%");
    let roaming = (roaming, "%APPDATA%");
    let ((current, current_name), (former, former_name)) = match profile {
        ProfileStorage::KeepsLocalFiles => (local, roaming),
        ProfileStorage::MayDeleteLocalFiles => (roaming, local),
    };
    let current = current.ok_or_else(|| StoreError::DatabaseUnreachable {
        location: format!("{current_name}\\shale\\shale.db"),
        reason: "Windows did not return this folder".to_owned(),
    })?;
    let former = match former {
        Some(dir) if dir == current => FormerLocation::None,
        Some(dir) => FormerLocation::At(database_in(&dir)),
        None => FormerLocation::Unresolved {
            location: format!("{former_name}\\shale\\shale.db"),
        },
    };
    Ok((database_in(&current), former))
}

impl Store {
    /// Opens (creating if needed) the database at `path` and migrates it.
    ///
    /// The special path `:memory:` opens a private in-memory database.
    /// On Unix, the database file and any WAL/SHM sidecars are hardened to
    /// `0o600`, and symlink targets are rejected. On Windows, they receive a
    /// protected owner-only DACL (`current user + SYSTEM`), and symlinks or
    /// name-surrogate reparse points are rejected. The parent directory is
    /// hardened (`0o700` on Unix, protected owner-only DACL on Windows) only
    /// when it is created here or is Shale's own data directory; the
    /// permissions of any other existing directory are left unchanged.
    ///
    /// # Blocking Invariant
    /// Synchronous SQLite initialization and WAL/migration busy-retry backoff
    /// may block the calling thread. Never call directly from a Tokio
    /// multi-threaded async worker thread or UI thread; offload to
    /// `tokio::task::spawn_blocking` or run before starting the async runtime.
    pub fn open(path: impl AsRef<Path>, secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        let path = path.as_ref();
        if path.as_os_str() == ":memory:" {
            return Self::open_in_memory(secrets);
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_dir(parent)?;
        }
        #[cfg(any(unix, windows))]
        prepare_private_db_file(path)?;
        #[cfg(not(any(unix, windows)))]
        {
            reject_symlink_or_non_file(path)?;
            for suffix in SQLITE_SIDECAR_SUFFIXES {
                reject_symlink_or_non_file(&sidecar_path(path, suffix))?;
            }
        }

        let conn = Connection::open(path)?;
        let store = Self::init(conn, secrets, Some(path.to_path_buf()))?;
        #[cfg(any(unix, windows))]
        tighten_db_and_sidecar_permissions(path)?;
        Ok(store)
    }

    /// Opens a private in-memory database (tests and headless tooling).
    pub fn open_in_memory(secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        Self::init(Connection::open_in_memory()?, secrets, None)
    }

    /// Opens the database at [`default_db_path`], first moving one left at the
    /// other default location (see [`crate::relocate`]).
    ///
    /// See [`Store::open`] for the blocking-thread invariant.
    pub fn open_default(secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        let prepared = crate::relocate::prepare_default_database()?.ok_or_else(|| {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no per-user data directory available on this platform",
            ))
        })?;
        // `prepared` keeps other processes from moving the file until it is open.
        Self::open(&prepared.database.path, secrets)
    }

    fn init(
        mut conn: Connection,
        secrets: Arc<dyn SecretStore>,
        path: Option<PathBuf>,
    ) -> StoreResult<Self> {
        set_checkpointing(&conn, false)?;
        apply_connection_pragmas(&conn)?;
        let initial_data_version = read_data_version(&conn)?;
        migrations::run(&mut conn)?;
        seed_defaults_on_conn(&mut conn)?;
        // On every earlier failure `conn`, which must not checkpoint, is the only
        // connection being closed.
        set_checkpointing(&conn, true)?;
        let read_pool = path
            .as_ref()
            .map(|db_path| ReadPool::new(db_path.clone(), READ_POOL_SIZE));
        let store = Self {
            conn: Mutex::new(conn),
            waiting_writers: Arc::new(AtomicUsize::new(0)),
            read_pool,
            secrets,
            mcp_change_lock: Mutex::new(()),
            path,
            load_tree_calls: AtomicU64::new(0),
            knowledge_vectors: VectorMemory::default(),
            synced_state: Mutex::new(None),
            writer_data_version: AtomicI64::new(initial_data_version),
            schema_changed_underneath: AtomicI64::new(0),
        };
        // Has to happen before anything new is written. A problem with it must
        // not keep the user from their chats: every sync run tries it again.
        if let Err(err) = store.leave_log_of_copied_file() {
            tracing::warn!(error = %err, "could not check whether this database was restored");
        }
        Ok(store)
    }

    /// Filesystem path of the database, or `None` for in-memory stores.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Current [`DatabaseState`], and whether sync has already found nothing to
    /// send in it.
    pub(crate) fn database_state(&self) -> StoreResult<(DatabaseState, bool)> {
        let state = self.with_conn(|conn| DatabaseState::read(conn))?;
        let synced = self
            .synced_state
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        Ok((state, *synced == Some(state)))
    }

    /// Remembers that sync found nothing to send in `state`.
    pub(crate) fn set_synced_state(&self, state: DatabaseState) -> StoreResult<()> {
        *self
            .synced_state
            .lock()
            .map_err(|_| StoreError::LockPoisoned)? = Some(state);
        Ok(())
    }

    /// Like [`Self::with_tx`], for writes that touch nothing that is synced.
    /// They do not count as a change that sync has to look for.
    pub(crate) fn with_bookkeeping_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        self.with_bookkeeping_tx_timeout(None, f)
    }

    /// Like [`Self::with_bookkeeping_tx`], optionally bounding SQLite's
    /// `busy_timeout` for the duration of the transaction and restoring the
    /// default 5-second timeout before releasing the writer lock.
    pub(crate) fn with_bookkeeping_tx_timeout<T>(
        &self,
        busy_timeout: Option<Duration>,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut guard = self.lock()?;
        if let Some(timeout) = busy_timeout {
            guard.busy_timeout(timeout)?;
        }
        let result: StoreResult<_> = (|| {
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let data_version = self.ensure_schema_current(&tx)?;
            // Nothing else can write between these two reads.
            let before = DatabaseState::from_data_version(&tx, data_version);
            let out = f(&tx)?;
            let after = DatabaseState::read(&tx)?;
            tx.commit()?;
            Ok((before, after, out))
        })();
        if busy_timeout.is_some() {
            let _ = guard.busy_timeout(Duration::from_secs(5));
        }
        let (before, after, out) = result?;
        let mut synced = self
            .synced_state
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        if *synced == Some(before) {
            *synced = Some(after);
        }
        Ok(out)
    }

    /// Tells this database file from a copy of it. A backup that is restored, or
    /// a database that is copied to another machine, is a new file and gets
    /// another value. `None` if the platform cannot tell.
    pub(crate) fn file_identity(&self) -> Option<String> {
        let meta = std::fs::metadata(self.path.as_ref()?).ok()?;
        let created = meta
            .created()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since| since.as_nanos().to_string());
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut parts = Vec::from_iter(created);
        // Backup tools can restore the creation time, but not the file number.
        #[cfg(unix)]
        parts.push(std::os::unix::fs::MetadataExt::ino(&meta).to_string());
        (!parts.is_empty()).then(|| parts.join(":"))
    }

    /// Maximum number of dedicated read-only WAL connections in the read pool
    /// (`0` for in-memory stores, which fall back to the primary connection).
    #[must_use]
    pub fn read_pool_size(&self) -> usize {
        self.read_pool.as_ref().map_or(0, ReadPool::len)
    }

    /// Number of read-only WAL pool connections currently opened lazily.
    #[must_use]
    pub fn open_read_pool_connections(&self) -> usize {
        self.read_pool.as_ref().map_or(0, ReadPool::open_count)
    }

    /// The secret store used for API keys and MCP secret values.
    #[must_use]
    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.secrets
    }

    /// Total number of full [`Store::load_tree`] reads executed on this handle.
    #[must_use]
    pub fn load_tree_call_count(&self) -> u64 {
        self.load_tree_calls.load(Ordering::Relaxed)
    }

    pub(crate) fn record_load_tree_call(&self) {
        self.load_tree_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// Current schema version.
    pub fn schema_version(&self) -> StoreResult<i64> {
        self.with_read_conn(migrations::current_version)
    }

    /// Returns `(found, supported)` once this handle has detected that another
    /// (newer) process migrated the database above [`migrations::latest_version`].
    #[must_use]
    pub fn schema_changed_underneath(&self) -> Option<(i64, i64)> {
        let found = self.schema_changed_underneath.load(Ordering::Acquire);
        (found > 0).then(|| (found, migrations::latest_version()))
    }

    /// Cheaply checks whether another process has migrated this database to a
    /// newer schema version. Uses `PRAGMA data_version` to skip querying
    /// `schema_migrations` when no other connection has committed since the
    /// last check, and latches the error for subsequent writes.
    pub fn check_schema_version(&self) -> StoreResult<()> {
        if let Some((found, supported)) = self.schema_changed_underneath() {
            return Err(StoreError::SchemaChangedUnderneath { found, supported });
        }
        if let Some(pool) = &self.read_pool {
            pool.with_slot_mut(|slot| {
                let conn = slot.conn.as_ref().ok_or(StoreError::LockPoisoned)?;
                let data_version = read_data_version(conn)?;
                if slot.checked_data_version == Some(data_version) {
                    return Ok(());
                }
                let supported = migrations::latest_version();
                let found = migrations::current_version(conn)?;
                if found > supported {
                    self.schema_changed_underneath
                        .store(found, Ordering::Release);
                    return Err(StoreError::SchemaChangedUnderneath { found, supported });
                }
                slot.checked_data_version = Some(data_version);
                Ok(())
            })
        } else {
            let guard = self.lock()?;
            self.ensure_schema_current(&guard).map(|_| ())
        }
    }

    /// Verifies that the database schema has not advanced past
    /// [`migrations::latest_version`], returning the verified `PRAGMA data_version`.
    /// Caller must hold `self.conn`.
    fn ensure_schema_current(&self, conn: &Connection) -> StoreResult<i64> {
        if let Some((found, supported)) = self.schema_changed_underneath() {
            return Err(StoreError::SchemaChangedUnderneath { found, supported });
        }
        let data_version = read_data_version(conn)?;
        if data_version == self.writer_data_version.load(Ordering::Relaxed) {
            return Ok(data_version);
        }
        let supported = migrations::latest_version();
        let found = migrations::current_version(conn)?;
        if found > supported {
            self.schema_changed_underneath
                .store(found, Ordering::Release);
            return Err(StoreError::SchemaChangedUnderneath { found, supported });
        }
        self.writer_data_version
            .store(data_version, Ordering::Relaxed);
        Ok(data_version)
    }

    /// Asks SQLite to release clean cached pages across the primary writer
    /// connection and every currently idle read-pool connection via
    /// `PRAGMA shrink_memory`. Busy connections are skipped without blocking.
    pub fn shrink_memory(&self) -> StoreResult<()> {
        shrink_connection_memory(&self.conn)?;
        if let Some(pool) = &self.read_pool {
            pool.shrink_memory()?;
        }
        Ok(())
    }

    fn lock(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        match self.conn.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => {
                return recover_connection(&self.conn, poisoned);
            }
            Err(TryLockError::WouldBlock) => {}
        }
        let _waiting = WaitingWriter::register(&self.waiting_writers);
        lock_connection(&self.conn)
    }

    /// Slots of the read pool, some of which may not hold a connection yet.
    fn read_slots(&self) -> impl Iterator<Item = &Mutex<ReadPoolSlot>> {
        self.read_pool.iter().flat_map(|pool| &pool.slots)
    }

    /// Number of threads currently blocked on the writer connection.
    pub(crate) fn waiting_writers(&self) -> &Arc<AtomicUsize> {
        &self.waiting_writers
    }

    /// Runs `f` with exclusive access to the primary (writer) connection.
    pub(crate) fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut guard = self.lock()?;
        self.ensure_schema_current(&guard)?;
        f(&mut guard)
    }

    /// Runs a read-only query `f` on a connection from the WAL read-only pool
    /// when file-backed, or falls back to the primary connection for `:memory:`
    /// databases.
    pub(crate) fn with_read_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        if let Some(pool) = &self.read_pool {
            pool.with_conn(f)
        } else {
            let guard = self.lock()?;
            f(&guard)
        }
    }

    /// Runs a multi-statement read-only query inside a `DEFERRED` read
    /// transaction so all statements observe a single consistent WAL snapshot
    /// without taking a write lock.
    pub(crate) fn with_read_snapshot<T>(
        &self,
        f: impl FnOnce(&Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        self.with_read_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Runs `f` inside a `BEGIN IMMEDIATE` write transaction that commits on
    /// `Ok` and rolls back on `Err`.
    ///
    /// Acquiring the write lock immediately ensures concurrent writers
    /// serialize cleanly through `busy_timeout` instead of hitting
    /// `SQLITE_BUSY` on read-to-write lock upgrades.
    pub(crate) fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut guard = self.lock()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.ensure_schema_current(&tx)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }
}

/// One-time seed flags that are already recorded in `app_settings`.
#[derive(Default)]
struct SeedFlags {
    presets: bool,
    providers: bool,
    prompts: bool,
    local_private_text: bool,
}

/// Reads all seed flags using a single query on the primary connection.
fn existing_seed_flags(conn: &Connection) -> StoreResult<SeedFlags> {
    let mut stmt = conn.prepare("SELECT key FROM app_settings WHERE key IN (?1, ?2, ?3, ?4)")?;
    let mut rows = stmt.query(rusqlite::params![
        SEED_PRESETS_FLAG,
        SEED_PROVIDERS_FLAG,
        SEED_PROMPT_TEMPLATES_FLAG,
        LOCAL_PRIVATE_TEXT_FLAG
    ])?;
    let mut flags = SeedFlags::default();
    while let Some(row) = rows.next()? {
        match row.get::<_, String>(0)?.as_str() {
            SEED_PRESETS_FLAG => flags.presets = true,
            SEED_PROVIDERS_FLAG => flags.providers = true,
            SEED_PROMPT_TEMPLATES_FLAG => flags.prompts = true,
            LOCAL_PRIVATE_TEXT_FLAG => flags.local_private_text = true,
            _ => {}
        }
    }
    Ok(flags)
}

/// Seeds built-in presets, default provider configs, and starter `/` prompt
/// templates exactly once directly on the open writer connection.
///
/// Existing databases complete with a single read query and zero write
/// transactions; fresh databases seed all missing sets inside a single
/// `BEGIN IMMEDIATE` transaction (re-checking flags inside the transaction so
/// concurrent first-run opens never race).
fn seed_defaults_on_conn(conn: &mut Connection) -> StoreResult<()> {
    let flags = existing_seed_flags(conn)?;
    if flags.presets && flags.providers && flags.prompts && flags.local_private_text {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let flags = existing_seed_flags(&tx)?;
    if !flags.presets {
        for (idx, preset) in shale_core::builtin_presets().iter().enumerate() {
            crate::repo::upsert_preset_tx(&tx, preset, idx as i64)?;
        }
        crate::repo::set_setting_tx(&tx, SEED_PRESETS_FLAG, "1")?;
    }
    if !flags.providers {
        for (idx, cfg) in shale_core::ProviderConfig::default_configs()
            .iter()
            .enumerate()
        {
            crate::repo::upsert_provider_config_tx(&tx, cfg, idx as i64)?;
        }
        crate::repo::set_setting_tx(&tx, SEED_PROVIDERS_FLAG, "1")?;
    }
    if !flags.prompts {
        for template in shale_core::builtin_prompt_templates() {
            crate::repo::upsert_prompt_template_tx(&tx, &template)?;
        }
        crate::repo::set_setting_tx(&tx, SEED_PROMPT_TEMPLATES_FLAG, "1")?;
    }
    if !flags.local_private_text {
        correct_local_private_text(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

/// Replaces the old "Local Private" text in databases seeded by earlier versions.
/// Text that the user changed is kept.
fn correct_local_private_text(tx: &rusqlite::Transaction<'_>) -> StoreResult<()> {
    let current = shale_core::builtin_presets()
        .into_iter()
        .find(|preset| preset.name == LOCAL_PRIVATE_PRESET_NAME);
    if let Some(current) = current {
        // `CASE` keeps a damaged row from failing the whole update, and with it
        // the opening of the database.
        for (field, old, new) in [
            (
                "$.description",
                OLD_LOCAL_PRIVATE_DESCRIPTION,
                &current.description,
            ),
            (
                "$.system_prompt",
                OLD_LOCAL_PRIVATE_PROMPT,
                &current.system_prompt,
            ),
        ] {
            tx.execute(
                "UPDATE presets SET data_json = json_set(data_json, ?1, ?2)
                 WHERE id = ?3
                   AND CASE WHEN json_valid(data_json)
                       THEN json_extract(data_json, ?1) = ?4 ELSE 0 END",
                rusqlite::params![field, new, current.id.to_string(), old],
            )?;
        }
        // Choosing a preset copies its prompt into the preferences, and that copy
        // is what the next message sends.
        tx.execute(
            "UPDATE app_settings SET value = json_set(value, ?1, ?2)
             WHERE key = ?3
               AND CASE WHEN json_valid(value)
                   THEN json_extract(value, ?1) = ?4 ELSE 0 END",
            rusqlite::params![
                "$.model_params.system_prompt",
                current.system_prompt,
                PREFERENCES_SETTING_KEY,
                OLD_LOCAL_PRIVATE_PROMPT
            ],
        )?;
    }
    crate::repo::set_setting_tx(tx, LOCAL_PRIVATE_TEXT_FLAG, "1")
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use shale_core::{
        AppPreferences, Conversation, Message, MessageStatus, ProviderKind, TokenUsage,
    };
    use tempfile::tempdir;

    use super::{
        FormerLocation, MemoryMapPause, ProfileStorage, Store, database_in,
        default_database_locations, default_db_path, is_name_taken, memory_map_size,
        profile_storage, windows_database_locations, write_private_temp_sibling,
    };
    use crate::{IntegrityCheckCancel, MemorySecretStore, StoreError, StoreResult};

    #[test]
    fn memory_map_pause_covers_every_connection_and_restores_it() {
        let dir = tempdir().unwrap();
        let store = Store::open(
            dir.path().join("mapped.db"),
            Arc::new(MemorySecretStore::new()),
        )
        .unwrap();
        // Production connections are not mapped, so map the writer and one reader here.
        store.list_presets().unwrap();
        assert_eq!(store.open_read_pool_connections(), 1);
        let map = |conn: &rusqlite::Connection| {
            conn.execute_batch("PRAGMA mmap_size = 1048576;").unwrap();
        };
        store
            .with_conn(|conn| {
                map(conn);
                Ok(())
            })
            .unwrap();
        store
            .with_read_conn(|conn| {
                map(conn);
                Ok(())
            })
            .unwrap();
        let sizes = || -> Vec<i64> {
            [
                store.with_conn(|conn| memory_map_size(conn)).unwrap(),
                store.with_read_conn(memory_map_size).unwrap(),
            ]
            .into()
        };
        let before = sizes();
        assert!(before.iter().all(|size| *size > 0), "{before:?}");

        let cancel = IntegrityCheckCancel::new();
        let mut pause = MemoryMapPause::new(&store, &cancel);
        pause.pause().unwrap();
        // A second call must not take 0 for the size to restore.
        pause.pause().unwrap();
        assert!(sizes().iter().all(|size| *size == 0));

        drop(pause);
        assert_eq!(sizes(), before);
    }

    #[test]
    fn default_database_locations_follow_the_platform() {
        let local = dirs::data_local_dir().expect("local data directory");
        let roaming = dirs::data_dir().expect("data directory");
        let expected = if cfg!(windows) {
            assert_ne!(local, roaming);
            match profile_storage() {
                ProfileStorage::KeepsLocalFiles => (local, FormerLocation::At(roaming)),
                ProfileStorage::MayDeleteLocalFiles => (roaming, FormerLocation::At(local)),
            }
        } else {
            assert_eq!(profile_storage(), ProfileStorage::KeepsLocalFiles);
            (local, FormerLocation::None)
        };
        let former = match expected.1 {
            FormerLocation::At(dir) => FormerLocation::At(database_in(&dir)),
            other => other,
        };
        let current = database_in(&expected.0);
        assert_eq!(default_db_path(), Some(current.clone()));
        assert_eq!(
            default_database_locations().unwrap(),
            Some((current, former))
        );
    }

    #[test]
    fn windows_default_never_uses_a_folder_that_sign_out_may_delete() {
        let local = std::path::PathBuf::from("AppData/Local");
        let roaming = std::path::PathBuf::from("AppData/Roaming");
        let locations = |local: Option<&std::path::PathBuf>, roaming: Option<&_>, profile| {
            windows_database_locations(local.cloned(), roaming.cloned(), profile)
        };

        assert_eq!(
            locations(
                Some(&local),
                Some(&roaming),
                ProfileStorage::KeepsLocalFiles
            )
            .unwrap(),
            (
                database_in(&local),
                FormerLocation::At(database_in(&roaming))
            )
        );
        assert_eq!(
            locations(
                Some(&local),
                Some(&roaming),
                ProfileStorage::MayDeleteLocalFiles
            )
            .unwrap(),
            (
                database_in(&roaming),
                FormerLocation::At(database_in(&local))
            )
        );

        // Windows names no folder while its server is unreachable. That is not
        // the same as having no such folder.
        let (current, former) =
            locations(Some(&local), None, ProfileStorage::KeepsLocalFiles).unwrap();
        assert_eq!(current, database_in(&local));
        assert!(matches!(former, FormerLocation::Unresolved { .. }));
        assert!(matches!(
            locations(Some(&local), None, ProfileStorage::MayDeleteLocalFiles),
            Err(StoreError::DatabaseUnreachable { .. })
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn flush_falls_back_only_if_the_file_system_does_not_support_it_426() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("export.md")).unwrap();
        let flush =
            |code| super::flush_or_fall_back(&file, Err(std::io::Error::from_raw_os_error(code)));
        const ENOTSUP: i32 = 45;
        const EIO: i32 = 5;
        assert!(flush(ENOTSUP).is_ok());
        assert_eq!(flush(EIO).unwrap_err().raw_os_error(), Some(EIO));
    }

    /// Shale can quit during an export and leave its temporary file behind. A later export into
    /// the same folder removes it, but no file that Shale did not name or may still be writing.
    #[test]
    fn exports_remove_only_old_temp_files_that_shale_named_426() {
        use std::time::SystemTime;

        let dir = tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - 2 * super::ABANDONED_TEMP_FILE_AGE;
        let id_from = |time: SystemTime| {
            let since_epoch = time.duration_since(SystemTime::UNIX_EPOCH).unwrap();
            let seconds = since_epoch.as_secs();
            uuid::Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
        };
        let create = |name: String, modified: SystemTime| {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).unwrap();
            file.set_modified(modified).unwrap();
            path
        };

        let abandoned = create(super::temp_file_name(id_from(old)), old);
        let kept = [
            create(super::temp_file_name(id_from(now)), old),
            create(super::temp_file_name(id_from(old)), now),
            create(super::temp_file_name(uuid::Uuid::new_v4()), old),
            // Version 1 with a date in 1582, which Windows cannot represent as a system time.
            create(
                ".shale-export-00000000-0000-1000-8000-000000000000.tmp".into(),
                old,
            ),
            create(format!(".shale-export-{}.tmp", id_from(old).simple()), old),
            create(format!(".shale-export-{}.tmp.md", id_from(old)), old),
            create(".shale-export-notes.tmp".into(), old),
            create("notes.md".into(), old),
        ];
        let folder = dir.path().join(super::temp_file_name(id_from(old)));
        std::fs::create_dir(&folder).unwrap();

        super::write_private_file_unique(dir.path().join("export.md"), b"export").unwrap();
        assert!(!abandoned.exists());
        for path in kept.iter().chain([&folder]) {
            assert!(path.exists(), "{}", path.display());
        }
    }

    #[test]
    fn access_denied_means_taken_only_if_the_name_exists_491() {
        use std::io::{Error, ErrorKind};

        let dir = tempdir().unwrap();
        // Windows answers an exclusive create over a folder with "access denied".
        let folder = dir.path().join("main (2).py");
        std::fs::create_dir(&folder).unwrap();
        let free = dir.path().join("main (3).py");
        let denied = Error::from(ErrorKind::PermissionDenied);
        assert!(is_name_taken(&denied, &folder));
        assert!(!is_name_taken(&denied, &free), "a real permission error");
        assert!(is_name_taken(&ErrorKind::AlreadyExists.into(), &folder));
        assert!(!is_name_taken(&ErrorKind::NotFound.into(), &folder));
    }

    /// Checks both ways to give an export its final name. Each must refuse a taken name,
    /// keep the temporary file for the next attempt, and then move it to a free name.
    #[test]
    fn exports_get_their_final_name_without_replacing_anything_491() {
        for use_placeholder in [false, true] {
            let dir = tempdir().unwrap();
            let file = dir.path().join("notes.md");
            std::fs::write(&file, "original").unwrap();
            let folder = dir.path().join("notes (2).md");
            std::fs::create_dir(&folder).unwrap();
            let free = dir.path().join("notes (3).md");

            let mut tmp =
                write_private_temp_sibling(&free, false, |file| Ok(file.write_all(b"export")?))
                    .unwrap();
            let tmp_path = tmp.path.clone();
            let mut persist = |destination: &std::path::Path| {
                if use_placeholder {
                    return tmp.persist_over_placeholder(destination).unwrap();
                }
                match tmp.persist_new(destination) {
                    Ok(()) => true,
                    Err(err) => {
                        assert!(is_name_taken(&err, destination), "{err:?}");
                        false
                    }
                }
            };
            for taken in [&file, &folder] {
                assert!(!persist(taken));
                assert!(tmp_path.exists());
            }
            assert!(persist(&free));
            drop(tmp);

            assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
            assert!(folder.is_dir());
            assert_eq!(std::fs::read_to_string(&free).unwrap(), "export");
            assert!(!tmp_path.exists());
            #[cfg(windows)]
            {
                let dacl = crate::windows_acl::inspect_path_dacl(&free).unwrap();
                assert!(dacl.is_protected, "{dacl:?}");
                assert!(!dacl.has_inherited_aces, "{dacl:?}");
                assert!(!dacl.has_builtin_users_ace, "{dacl:?}");
                assert!(!dacl.has_everyone_ace, "{dacl:?}");
                assert!(!dacl.has_unexpected_trustees, "{dacl:?}");
                assert!(dacl.has_current_user_full_control, "{dacl:?}");
                assert!(dacl.has_system_full_control, "{dacl:?}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_persist_over_placeholder_strips_broad_parent_aces() {
        let dir = tempdir().unwrap();
        let broad = dir.path().join("shared");
        std::fs::create_dir(&broad).unwrap();
        let output = std::process::Command::new("icacls")
            .arg(&broad)
            .arg("/grant")
            .arg("*S-1-5-32-545:(OI)(CI)F")
            .arg("/grant")
            .arg("*S-1-1-0:(OI)(CI)R")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "icacls failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let dest = broad.join("placeholder-export.md");
        let mut tmp =
            write_private_temp_sibling(&dest, false, |file| Ok(file.write_all(b"private")?))
                .unwrap();
        assert!(tmp.persist_over_placeholder(&dest).unwrap());
        drop(tmp);

        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "private");
        let dacl = crate::windows_acl::inspect_path_dacl(&dest).unwrap();
        assert!(dacl.is_protected, "{dacl:?}");
        assert!(!dacl.has_inherited_aces, "{dacl:?}");
        assert!(!dacl.has_builtin_users_ace, "{dacl:?}");
        assert!(!dacl.has_everyone_ace, "{dacl:?}");
        assert!(!dacl.has_authenticated_users_ace, "{dacl:?}");
        assert!(!dacl.has_unexpected_trustees, "{dacl:?}");
        assert!(dacl.has_current_user_full_control, "{dacl:?}");
        assert!(dacl.has_system_full_control, "{dacl:?}");
    }

    /// In a folder that allows creating files but not deleting them, the placeholder cannot
    /// be removed. It must not count as a taken name, or every number leaves an empty file.
    /// Only macOS can set up such a folder without root, with an access control list.
    #[cfg(target_os = "macos")]
    #[test]
    fn export_stops_in_a_folder_that_forbids_deleting_491() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("notes.md"), "original").unwrap();
        let chmod = |args: &[&str]| {
            let status = std::process::Command::new("/bin/chmod")
                .args(args)
                .arg(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };

        chmod(&["+a", "everyone deny delete_child"]);
        let result = super::write_private_file_unique(dir.path().join("notes.md"), b"export");
        // Lets the temporary folder be deleted, also if an assertion below fails.
        chmod(&["-N"]);

        let Err(crate::StoreError::Io(err)) = result else {
            panic!("expected an I/O error, got {result:?}");
        };
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        let original = std::fs::read_to_string(dir.path().join("notes.md")).unwrap();
        assert_eq!(original, "original");
        assert!(dir.path().join("notes (2).md").exists());
        // The original, one placeholder and the temporary file.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_panic_while_using_a_connection_does_not_disable_the_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(
            dir.path().join("panic.db"),
            Arc::new(MemorySecretStore::new()),
        )
        .expect("open store");
        store.set_setting("kept", "1").expect("write before panic");

        let write_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.with_conn(|conn| -> StoreResult<()> {
                conn.execute_batch("BEGIN IMMEDIATE; DELETE FROM app_settings;")?;
                std::panic::resume_unwind(Box::new("importer bug"));
            })
        }));
        assert!(write_panic.is_err());
        let read_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.with_read_conn(|_| -> StoreResult<()> {
                std::panic::resume_unwind(Box::new("reader bug"));
            })
        }));
        assert!(read_panic.is_err());

        assert_eq!(
            store
                .get_setting("kept")
                .expect("read after panic")
                .as_deref(),
            Some("1"),
            "the interrupted transaction must be rolled back"
        );
        store.set_setting("later", "2").expect("write after panic");
        for _ in 0..8 {
            store.schema_version().expect("every pooled reader works");
        }
    }

    #[test]
    fn reads_proceed_while_store_write_mutex_and_tx_are_held() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("wal_read_pool.db");
        let docs_dir = dir.path().join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        std::fs::write(
            docs_dir.join("guide.md"),
            "# Guide\nSQLite WAL allows concurrent readers while a writer transaction is active.\n",
        )
        .unwrap();

        let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
        assert!(store.read_pool_size() >= 2);

        let conv = Conversation::new("Concurrent Read Pool Chat");
        store.create_conversation(&conv).unwrap();
        let mut msg = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            "SQLite WAL concurrency needle_token verification",
            MessageStatus::Complete,
        );
        msg.usage = Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..TokenUsage::default()
        });
        store.insert_message(&msg).unwrap();
        store.set_setting("theme", "dark").unwrap();

        let folder = store.add_knowledge_folder("Guide Docs", &docs_dir).unwrap();
        store.index_knowledge_folder(&folder.id).unwrap();

        let (entered_tx_tx, entered_tx_rx) = mpsc::channel();
        let (release_tx_tx, release_tx_rx) = mpsc::channel();

        let writer_store = Arc::clone(&store);
        let writer = thread::spawn(move || {
            writer_store
                .with_tx(|tx| {
                    tx.execute(
                        "INSERT OR REPLACE INTO app_settings (key, value) VALUES (?1, ?2)",
                        rusqlite::params!["in_flight", "1"],
                    )?;
                    entered_tx_tx.send(()).unwrap();
                    release_tx_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("reads should finish and release writer tx");
                    Ok(())
                })
                .unwrap();
        });

        // Wait until the writer holds BOTH `Store::conn` mutex and SQLite's BEGIN IMMEDIATE lock.
        entered_tx_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer entered transaction");

        // Every read query must succeed concurrently through the WAL read pool
        // BEFORE the writer releases its transaction.
        let reader_store = Arc::clone(&store);
        let conv_id = conv.id;
        let msg_id = msg.id;
        let folder_id = folder.id;
        let (reads_done_tx, reads_done_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            assert_eq!(reader_store.list_conversations().unwrap().len(), 1);
            assert_eq!(reader_store.load_tree(conv_id).unwrap().len(), 1);
            assert!(reader_store.conversation_exists(conv_id).unwrap());
            assert_eq!(
                reader_store.get_conversation(conv_id).unwrap().title,
                "Concurrent Read Pool Chat"
            );
            assert_eq!(reader_store.get_message(msg_id).unwrap().id, msg_id);
            assert_eq!(reader_store.count_messages().unwrap(), 1);
            let (hits, _) = reader_store.search_messages("needle_token", 10).unwrap();
            assert_eq!(hits.len(), 1);
            let cost = reader_store.compute_cost_summary().unwrap();
            assert_eq!(cost.total_requests, 1);
            assert!(!reader_store.list_presets().unwrap().is_empty());
            assert!(!reader_store.list_provider_configs().unwrap().is_empty());
            assert_eq!(
                reader_store.get_setting("theme").unwrap().as_deref(),
                Some("dark")
            );
            // Uncommitted write must not be visible to readers.
            assert_eq!(reader_store.get_setting("in_flight").unwrap(), None);
            assert_eq!(reader_store.list_knowledge_folders().unwrap().len(), 1);
            assert_eq!(
                reader_store.get_knowledge_folder(&folder_id).unwrap().id,
                folder_id
            );
            let kb = reader_store
                .query_knowledge(None, "concurrent readers", 5)
                .unwrap();
            assert!(!kb.passages.is_empty());
            reads_done_tx.send(()).unwrap();
        });

        reads_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("read queries stalled behind active write transaction");
        release_tx_tx.send(()).unwrap();

        reader.join().expect("reader thread panicked");
        writer.join().expect("writer thread panicked");

        // Once committed, the write is immediately visible through the read pool.
        assert_eq!(
            store.get_setting("in_flight").unwrap().as_deref(),
            Some("1")
        );
    }

    #[test]
    fn in_memory_store_falls_back_to_primary_connection() {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(store.read_pool_size(), 0);
        let conv = Conversation::new("In-Memory Chat");
        store.create_conversation(&conv).unwrap();
        store
            .insert_message(&Message::user(conv.id, None, "Hello in-memory"))
            .unwrap();
        assert_eq!(store.list_conversations().unwrap().len(), 1);
        assert_eq!(store.load_tree(conv.id).unwrap().len(), 1);
        let (hits, _) = store.search_messages("in-memory", 5).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].source, shale_core::SearchHitSource::Title);
        assert_eq!(hits[1].source, shale_core::SearchHitSource::Content);
        assert_eq!(store.compute_cost_summary().unwrap().total_requests, 0);
    }

    #[test]
    fn prompt_templates_seed_unique_slug_and_crud_roundtrip() {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();

        // Built-in starter templates are seeded once on open.
        let seeded = store.list_prompt_templates().unwrap();
        assert!(
            seeded.iter().any(|t| t.command == "/review"),
            "expected built-in /review template"
        );
        assert!(
            seeded.iter().any(|t| t.command == "/explain"),
            "expected built-in /explain template"
        );

        // Insert custom template and verify CRUD roundtrip.
        let mut custom = shale_core::PromptTemplate::new(
            "/standup",
            "Daily Standup",
            "Draft a {{tone|default=concise}} standup for {{project}} on {{date}}.",
        );
        custom.description = "Summarize yesterday, today, blockers".into();
        custom.category = shale_core::PromptCategory::Writing;
        custom.tags = vec!["team".into(), "status".into()];
        store.upsert_prompt_template(&custom).unwrap();

        let loaded = store.get_prompt_template("/standup").unwrap();
        assert_eq!(loaded.id, custom.id);
        assert_eq!(loaded.command, "/standup");
        assert_eq!(loaded.title, "Daily Standup");
        assert_eq!(loaded.category, shale_core::PromptCategory::Writing);
        assert_eq!(loaded.tags, vec!["team".to_owned(), "status".to_owned()]);
        assert_eq!(loaded.use_count, 0);

        // Unique slug enforcement: a distinct ID claiming the same slug must fail.
        let mut duplicate_slug =
            shale_core::PromptTemplate::new("/standup", "Conflicting Standup", "Body");
        duplicate_slug.id = "custom:different-id".into();
        assert!(
            store.upsert_prompt_template(&duplicate_slug).is_err(),
            "expected UNIQUE(slug) constraint violation for distinct ID"
        );

        // Update existing template in place by matching ID.
        custom.title = "Updated Standup".into();
        store.upsert_prompt_template(&custom).unwrap();
        assert_eq!(
            store.get_prompt_template("standup").unwrap().title,
            "Updated Standup"
        );

        // Record use increments use_count and sorts it ahead of unused entries.
        assert!(store.record_prompt_template_use("/standup").unwrap());
        assert!(store.record_prompt_template_use("standup").unwrap());
        let after_use = store.get_prompt_template("/standup").unwrap();
        assert_eq!(after_use.use_count, 2);

        // Delete removes it cleanly.
        assert!(store.delete_prompt_template("/standup").unwrap());
        assert!(store.get_prompt_template("/standup").is_err());
    }

    #[test]
    fn local_private_offline_claim_is_corrected_once_and_user_text_is_kept() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("shale.db");
        let open = || Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
        let builtin = shale_core::builtin_presets()
            .into_iter()
            .find(|p| p.name == "Local Private")
            .unwrap();

        let store = open();
        let mut old = builtin.clone();
        old.description = super::OLD_LOCAL_PRIVATE_DESCRIPTION.into();
        old.system_prompt = "My own prompt".into();
        store.upsert_preset(&old).unwrap();
        store
            .with_tx(|tx| {
                tx.execute(
                    "DELETE FROM app_settings WHERE key = ?1",
                    [super::LOCAL_PRIVATE_TEXT_FLAG],
                )?;
                Ok(())
            })
            .unwrap();
        drop(store);

        let corrected = open().get_preset(builtin.id).unwrap();
        assert_eq!(corrected.description, builtin.description);
        assert_eq!(corrected.system_prompt, "My own prompt");
    }

    #[test]
    fn local_private_prompt_in_saved_preferences_is_corrected_once_unless_changed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("shale.db");
        let open = || Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
        let save_prompt = |store: &Store, prompt: &str| {
            let mut preferences = AppPreferences::default();
            preferences.model_params.system_prompt = Some(prompt.to_owned());
            store
                .set_setting_json(super::PREFERENCES_SETTING_KEY, &preferences)
                .unwrap();
            preferences
        };
        let saved = |store: &Store| {
            store
                .get_setting_json::<AppPreferences>(super::PREFERENCES_SETTING_KEY)
                .unwrap()
                .unwrap()
        };
        let old = super::OLD_LOCAL_PRIVATE_PROMPT;
        let builtin = shale_core::builtin_presets()
            .into_iter()
            .find(|p| p.name == super::LOCAL_PRIVATE_PRESET_NAME)
            .unwrap();

        // Only the exact old text is replaced, and every other preference stays.
        let edited = format!("{old} Answer in French.");
        for (before, after) in [
            (old, builtin.system_prompt.as_str()),
            (edited.as_str(), edited.as_str()),
        ] {
            let store = open();
            let mut expected = save_prompt(&store, before);
            store
                .delete_setting(super::LOCAL_PRIVATE_TEXT_FLAG)
                .unwrap();
            drop(store);
            expected.model_params.system_prompt = Some(after.to_owned());
            assert_eq!(saved(&open()), expected);
        }

        // After the one correction, old text that the user puts back is kept.
        save_prompt(&open(), old);
        assert_eq!(
            saved(&open()).model_params.system_prompt.as_deref(),
            Some(old)
        );

        // Preferences that cannot be read must not stop the database from opening.
        let store = open();
        store
            .set_setting(super::PREFERENCES_SETTING_KEY, "{broken")
            .unwrap();
        store
            .delete_setting(super::LOCAL_PRIVATE_TEXT_FLAG)
            .unwrap();
        drop(store);
        open();
    }

    #[test]
    fn prompt_templates_migration_upgrades_v2_database() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("legacy_v2.db");

        // Build a genuine v2 database by applying only migrations 1 and 2.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (
                    version    INTEGER PRIMARY KEY NOT NULL,
                    name       TEXT NOT NULL,
                    applied_at INTEGER NOT NULL
                );",
            )
            .unwrap();
            for m in crate::migrations::MIGRATIONS
                .iter()
                .filter(|m| m.version <= 2)
            {
                conn.execute_batch(m.sql).unwrap();
                conn.execute(
                    "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                    rusqlite::params![m.version, m.name],
                )
                .unwrap();
            }
            assert_eq!(crate::migrations::current_version(&conn).unwrap(), 2);
            conn.execute(
                "INSERT INTO conversations (id, title, pinned, created_at, updated_at)
                 VALUES ('00000000-0000-0000-0000-000000000001', 'Legacy v2 Chat', 0, 1000, 1000)",
                [],
            )
            .unwrap();
        }

        // Opening via Store upgrades v2 -> latest (v7) and seeds prompt_templates cleanly.
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        let convs = store.list_conversations().unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, "Legacy v2 Chat");

        let prompts = store.list_prompt_templates().unwrap();
        assert!(
            prompts.len() >= 6,
            "expected seeded starter prompt templates after v2 -> v7 upgrade"
        );
    }

    #[test]
    fn sqlite_retry_guard_allows_sync_current_thread_block_on_and_spawn_blocking() {
        // Plain OS thread.
        super::assert_not_tokio_async_worker("test_sync");
        super::sleep_for_sqlite_retry(Duration::from_millis(1), "test_sync");

        // Current-thread Tokio runtime (used by `#[tokio::test]`).
        let ct = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        ct.block_on(async {
            super::assert_not_tokio_async_worker("test_ct_block_on");
            super::sleep_for_sqlite_retry(Duration::from_millis(1), "test_ct_block_on");
            tokio::task::spawn_blocking(|| {
                super::assert_not_tokio_async_worker("test_ct_spawn_blocking");
                super::sleep_for_sqlite_retry(Duration::from_millis(1), "test_ct_spawn_blocking");
            })
            .await
            .expect("ct spawn_blocking");
        });

        // Multi-thread Tokio runtime: root `block_on` and `spawn_blocking` must succeed.
        let mt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("multi_thread runtime");
        mt.block_on(async {
            super::assert_not_tokio_async_worker("test_mt_block_on");
            super::sleep_for_sqlite_retry(Duration::from_millis(1), "test_mt_block_on");
            tokio::task::spawn_blocking(|| {
                let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))
                    .expect("Store::open_in_memory inside spawn_blocking");
                assert_eq!(store.list_conversations().unwrap().len(), 0);
                super::sleep_for_sqlite_retry(Duration::from_millis(1), "test_mt_spawn_blocking");
            })
            .await
            .expect("mt spawn_blocking");
        });
    }

    #[cfg(debug_assertions)]
    #[test]
    fn sqlite_retry_guard_panics_on_multithread_tokio_async_worker() {
        let mt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("multi_thread runtime");
        mt.block_on(async {
            let err = tokio::spawn(async {
                super::sleep_for_sqlite_retry(Duration::from_millis(1), "test_mt_async_worker");
            })
            .await
            .expect_err("expected debug_assert panic on multi-thread Tokio async worker");
            assert!(err.is_panic(), "expected panic join error, got: {err}");
        });
    }

    #[test]
    fn memory_pragmas_and_shrink_memory_bound_sqlite_retention() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("bounded_cache.db");
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();

        let (writer_cache_size, writer_mmap_size): (i64, i64) = store
            .with_conn(|conn| {
                let cache_size: i64 = conn.query_row("PRAGMA cache_size;", [], |row| row.get(0))?;
                let mmap_size: i64 = conn.query_row("PRAGMA mmap_size;", [], |row| row.get(0))?;
                Ok((cache_size, mmap_size))
            })
            .unwrap();
        assert_eq!(writer_cache_size, -8000);
        assert_eq!(writer_mmap_size, 0);

        let (reader_cache_size, reader_mmap_size): (i64, i64) = store
            .with_read_conn(|conn| {
                let cache_size: i64 = conn.query_row("PRAGMA cache_size;", [], |row| row.get(0))?;
                let mmap_size: i64 = conn.query_row("PRAGMA mmap_size;", [], |row| row.get(0))?;
                Ok((cache_size, mmap_size))
            })
            .unwrap();
        assert_eq!(reader_cache_size, -4000);
        assert_eq!(reader_mmap_size, 0);

        store.shrink_memory().unwrap();
    }

    #[test]
    fn lazy_read_pool_opens_on_demand_and_scales_under_concurrency() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("lazy_pool.db");

        // Fresh open: migrations and default seeding run on the writer connection
        // without eagerly opening any WAL read-pool connections.
        let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
        assert_eq!(store.read_pool_size(), super::READ_POOL_SIZE);
        assert_eq!(store.open_read_pool_connections(), 0);

        // Sequential reads lazily open and reuse a single read-pool connection.
        assert!(!store.list_presets().unwrap().is_empty());
        assert!(!store.list_provider_configs().unwrap().is_empty());
        assert!(!store.list_prompt_templates().unwrap().is_empty());
        assert_eq!(store.open_read_pool_connections(), 1);

        // Concurrent readers scale up by opening a second slot without blocking.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let s1 = Arc::clone(&store);
        let holder = thread::spawn(move || {
            s1.with_read_conn(|conn| {
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release holder");
                let _: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
                Ok(())
            })
            .unwrap();
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first reader entered");
        assert_eq!(store.count_messages().unwrap(), 0);
        assert_eq!(store.open_read_pool_connections(), 2);
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        drop(store);

        // Reopening an existing database also starts with 0 read-pool connections.
        let reopened = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(reopened.open_read_pool_connections(), 0);
        assert_eq!(
            reopened.schema_version().unwrap(),
            crate::migrations::latest_version()
        );
        assert_eq!(reopened.open_read_pool_connections(), 1);
    }

    #[test]
    fn writes_fail_with_schema_changed_underneath_after_synthetic_migration() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("schema_underneath.db");
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        let conv = Conversation::new("Before upgrade");
        store.create_conversation(&conv).unwrap();

        let supported = crate::migrations::latest_version();
        let found = supported + 1;
        let mut synthetic = Vec::with_capacity(crate::migrations::MIGRATIONS.len() + 1);
        for m in crate::migrations::MIGRATIONS {
            synthetic.push(crate::migrations::Migration {
                version: m.version,
                name: m.name,
                sql: m.sql,
            });
        }
        synthetic.push(crate::migrations::Migration {
            version: found,
            name: "synthetic_future_650",
            sql: "CREATE TABLE synthetic_future_650 (id INTEGER PRIMARY KEY);",
        });

        let mut conn_b = rusqlite::Connection::open(&db_path).unwrap();
        crate::migrations::run_with_migrations(&mut conn_b, &synthetic).unwrap();
        drop(conn_b);

        let err = store
            .insert_message(&Message::user(conv.id, None, "Must be refused"))
            .expect_err("write after newer migration must fail");
        assert!(
            matches!(
                err,
                StoreError::SchemaChangedUnderneath {
                    found: f,
                    supported: s,
                } if f == found && s == supported
            ),
            "unexpected error: {err:?}"
        );
        assert!(!crate::integrity::is_corrupt_store_error(&err));
        assert_eq!(store.schema_changed_underneath(), Some((found, supported)));
        assert!(store.load_tree(conv.id).unwrap().is_empty());

        // Subsequent writes via `with_conn` and focus checks remain latched.
        let setting_err = store
            .set_setting("after_upgrade", "1")
            .expect_err("with_conn write must also fail once latched");
        assert!(matches!(
            setting_err,
            StoreError::SchemaChangedUnderneath { .. }
        ));
        let check_err = store
            .check_schema_version()
            .expect_err("check_schema_version must remain latched");
        assert!(matches!(
            check_err,
            StoreError::SchemaChangedUnderneath { .. }
        ));
    }

    #[test]
    fn check_schema_version_ignores_non_migration_writes_and_catches_upgrades() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("schema_check.db");
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        store.check_schema_version().unwrap();

        let conn_b = rusqlite::Connection::open(&db_path).unwrap();
        conn_b
            .execute(
                "INSERT OR REPLACE INTO app_settings (key, value) VALUES ('peer_write', '1')",
                [],
            )
            .unwrap();
        store.check_schema_version().unwrap();
        store.set_setting("still_allowed", "yes").unwrap();
        assert_eq!(
            store.get_setting("still_allowed").unwrap().as_deref(),
            Some("yes")
        );

        let supported = crate::migrations::latest_version();
        let found = supported + 1;
        conn_b
            .execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, 'future', 0)",
                [found],
            )
            .unwrap();
        let err = store
            .check_schema_version()
            .expect_err("check_schema_version must detect newer schema");
        assert!(matches!(
            err,
            StoreError::SchemaChangedUnderneath {
                found: f,
                supported: s,
            } if f == found && s == supported
        ));
        assert!(matches!(
            store.set_setting("blocked", "no"),
            Err(StoreError::SchemaChangedUnderneath { .. })
        ));
    }

    #[test]
    fn open_regular_file_nofollow_verifies_identity_and_rejects_swaps_and_symlinks() {
        use super::open_regular_file_nofollow;

        let dir = tempdir().unwrap();
        let file_path = dir.path().join("export.json");
        std::fs::write(&file_path, r#"{"hello":"world"}"#).unwrap();

        let (file, identity) = open_regular_file_nofollow(&file_path, None).unwrap();
        #[cfg(any(unix, windows))]
        assert!(identity.file_id.is_some());
        drop(file);

        // Unchanged file matches its recorded identity.
        let (_, reopened_identity) =
            open_regular_file_nofollow(&file_path, Some(&identity)).unwrap();
        assert_eq!(reopened_identity, identity);

        // Directories are refused as non-regular files.
        let dir_err = open_regular_file_nofollow(dir.path(), None).unwrap_err();
        assert_eq!(dir_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(dir_err.to_string().contains("non-regular file"));

        // Modifying the file in place invalidates the recorded identity.
        std::fs::write(&file_path, r#"{"hello":"world-updated"}"#).unwrap();
        let mod_err = open_regular_file_nofollow(&file_path, Some(&identity)).unwrap_err();
        assert_eq!(mod_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(mod_err.to_string().contains("changed after inspection"));

        // Replacing with a new regular file of identical length changes (dev, ino) / file_index.
        let original_path = dir.path().join("original.json");
        let replacement_path = dir.path().join("replacement.json");
        std::fs::write(&original_path, "aaaa-1111").unwrap();
        let (_, orig_id) = open_regular_file_nofollow(&original_path, None).unwrap();
        std::fs::write(&replacement_path, "bbbb-2222").unwrap();
        std::fs::rename(&replacement_path, &original_path).unwrap();
        let swap_err = open_regular_file_nofollow(&original_path, Some(&orig_id)).unwrap_err();
        assert_eq!(swap_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(swap_err.to_string().contains("changed after inspection"));

        #[cfg(unix)]
        {
            let target = dir.path().join("secret.json");
            std::fs::write(&target, "secret").unwrap();
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();

            let link_err = open_regular_file_nofollow(&link, None).unwrap_err();
            assert_eq!(link_err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(link_err.to_string().contains("symbolic link"));

            // Swapping an inspected regular file for a symlink is rejected too.
            std::fs::remove_file(&original_path).unwrap();
            std::os::unix::fs::symlink(&target, &original_path).unwrap();
            let swapped_link_err =
                open_regular_file_nofollow(&original_path, Some(&orig_id)).unwrap_err();
            assert_eq!(swapped_link_err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(swapped_link_err.to_string().contains("symbolic link"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_file_nofollow_rejects_fifo_without_blocking() {
        use std::os::unix::fs::OpenOptionsExt as _;

        use super::{o_nofollow_flag, o_nonblock_flag, open_regular_file_nofollow};

        let dir = tempdir().unwrap();
        let fifo_path = dir.path().join("import.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed with {status}");

        // Direct call rejects the FIFO immediately without blocking.
        let fifo_err = open_regular_file_nofollow(&fifo_path, None).unwrap_err();
        assert_eq!(fifo_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(fifo_err.to_string().contains("non-regular file"));

        // Even if a FIFO is swapped in between symlink_metadata and open,
        // O_NOFOLLOW | O_NONBLOCK opens it non-blockingly so post-open fstat
        // immediately sees is_file() == false and rejects it.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(o_nofollow_flag() | o_nonblock_flag())
            .open(&fifo_path)
            .unwrap();
        assert!(!file.metadata().unwrap().is_file());
    }
}
