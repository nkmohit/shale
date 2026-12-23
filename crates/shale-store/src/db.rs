//! Connection management: opening, pragmas, migrations, and first-run seeding.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use shale_core::SecretStore;

use crate::error::{StoreError, StoreResult};
use crate::migrations;

/// SQLite sidecar suffixes that may exist alongside the main database file.
const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Standard 16-byte magic header present at byte 0 of every SQLite 3 database.
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Returns the platform-specific `O_NOFOLLOW` open flag on Unix targets so
/// `OpenOptionsExt::custom_flags` rejects trailing symlinks atomically in the
/// kernel without needing an external FFI crate.
#[cfg(unix)]
pub(crate) const fn o_nofollow_flag() -> i32 {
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

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn reject_symlink_or_non_file(path: &Path) -> StoreResult<()> {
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

fn ensure_private_dir(dir: &Path) -> StoreResult<()> {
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
                if mode & 0o1000 == 0 && (mode & 0o777) != 0o700 {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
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
            #[cfg(not(unix))]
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

#[cfg(unix)]
fn tighten_db_and_sidecar_permissions(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::PermissionsExt;

    // Use symlink_metadata + set_permissions (chmod) rather than open/close so
    // we do not disturb POSIX fcntl locks held by the live SQLite connection.
    let mut candidates = Vec::with_capacity(1 + SQLITE_SIDECAR_SUFFIXES.len());
    candidates.push(path.to_path_buf());
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        candidates.push(sidecar_path(path, suffix));
    }
    for candidate in candidates {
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
            Ok(meta) => {
                if (meta.permissions().mode() & 0o777) != 0o600 {
                    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600))?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
    }
    Ok(())
}

/// Writes `contents` to `path` with owner-only permissions (`0o600` on Unix),
/// refusing to follow or overwrite symbolic links.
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
                #[cfg(not(unix))]
                {
                    std::fs::create_dir_all(parent)?;
                }
            }
            Err(e) => return Err(StoreError::Io(e)),
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(o_nofollow_flag());
    }
    let mut file = opts.open(path)?;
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
    file.write_all(contents)?;
    file.flush()?;
    Ok(())
}

/// Atomically writes `contents` to `path` via a sibling temporary file with
/// owner-only permissions (`0o600` on Unix) followed by `rename`, refusing to
/// follow or overwrite symbolic links.
///
/// Guarantees that concurrent readers or crashes never observe a truncated file
/// and that the file is never world-readable at any point during creation.
///
/// Replaces an existing regular file. Use [`write_private_file_unique`] unless the user
/// confirmed that.
pub fn write_private_file_atomic(path: impl AsRef<Path>, contents: &[u8]) -> StoreResult<()> {
    let path = path.as_ref();
    let tmp = write_private_temp_sibling(path, contents)?;
    // Re-check destination right before atomic rename to reject symlink races.
    reject_symlink_or_non_file(path)?;
    tmp.persist(path)
}

/// Highest number that [`write_private_file_unique`] tries before it gives up.
const MAX_NUMBERED_NAME: u32 = 9_999;

/// Longest file name, in bytes, that common file systems accept.
const MAX_FILE_NAME_BYTES: usize = 255;

/// Like [`write_private_file_atomic`], but never replaces an existing file.
///
/// If `path` is taken, tries `name (2).ext`, `name (3).ext` and so on. Returns the path
/// that was written. A symbolic link or non-regular file at `path` itself is an error.
///
/// The file gets its final name only when it is complete. The exception is where the system
/// refuses both the no-replace rename and its replacement, if any: there, an empty file
/// briefly holds the name. `persist_over_placeholder` lists these cases.
pub fn write_private_file_unique(path: impl AsRef<Path>, contents: &[u8]) -> StoreResult<PathBuf> {
    let path = path.as_ref();
    let mut tmp = write_private_temp_sibling(path, contents)?;

    for number in 1..=MAX_NUMBERED_NAME {
        let candidate = if number == 1 {
            path.to_path_buf()
        } else {
            numbered_path(path, number)
        };
        match tmp.persist_new(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if is_name_taken(&e, &candidate) => {}
            // The systems report "not supported" with different errors, so every other
            // error leads to the second method. It fails too if the problem is real, and
            // that ends the export: only a taken name may lead to the next number.
            Err(_) => {
                if tmp.persist_over_placeholder(&candidate)? {
                    return Ok(candidate);
                }
            }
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
fn is_name_taken(error: &std::io::Error, path: &Path) -> bool {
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
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    /// Moves the file to `destination`, replacing a regular file there.
    fn persist(mut self, destination: &Path) -> StoreResult<()> {
        std::fs::rename(&self.path, destination)?;
        self.armed = false;
        Ok(())
    }

    /// Moves the file to `destination` in one step that fails if the name is taken.
    ///
    /// Uses a no-replace rename. On Linux, `tempfile` tries a hard link where that is not
    /// supported. On macOS it does not, because macOS reports that with another error.
    fn persist_new(&mut self, destination: &Path) -> std::io::Result<()> {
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
    fn persist_over_placeholder(&mut self, destination: &Path) -> std::io::Result<bool> {
        let mut reserve = std::fs::OpenOptions::new();
        reserve.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            reserve.mode(0o600);
        }
        match reserve.open(destination) {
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

/// Checks the export destination `path`, creates its folder if needed, and writes
/// `contents` to a new private temporary file next to it.
fn write_private_temp_sibling(path: &Path, contents: &[u8]) -> StoreResult<TempFileGuard> {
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
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(parent)?;
            }
        }
        Err(e) => return Err(StoreError::Io(e)),
    }

    let tmp_name = format!(".shale-export-{}.tmp", uuid::Uuid::now_v7());
    let tmp_path = parent.join(tmp_name);
    let guard = TempFileGuard {
        path: tmp_path.clone(),
        armed: true,
    };

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(o_nofollow_flag());
    }
    let mut file = opts.open(&tmp_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(guard)
}

/// Non-journal pragmas applied after `busy_timeout` and `journal_mode = WAL`.
const POST_WAL_PRAGMAS: &str = "PRAGMA foreign_keys = ON;
PRAGMA synchronous = NORMAL;
PRAGMA cache_size = -64000;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 268435456;";

/// Number of read-only SQLite connections kept in the WAL read pool for
/// file-backed databases.
const READ_POOL_SIZE: usize = 4;

/// Pragmas applied to each read-only WAL pool connection.
///
/// `busy_timeout` is set first so concurrent opens/checkpoints wait cleanly;
/// `query_only = ON` enforces read-only semantics at the SQLite layer in
/// addition to `SQLITE_OPEN_READ_ONLY`.
const READ_ONLY_PRAGMAS: &str = "PRAGMA busy_timeout = 5000;
PRAGMA query_only = ON;
PRAGMA foreign_keys = ON;
PRAGMA cache_size = -64000;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 268435456;";

/// Applies connection pragmas safely under concurrent first-run opens.
///
/// Sets `busy_timeout` first, then retries `PRAGMA journal_mode = WAL` on
/// transient `SQLITE_BUSY` / `SQLITE_LOCKED` errors (SQLite can return
/// `SQLITE_BUSY` immediately without invoking the busy handler when multiple
/// connections simultaneously attempt a `DELETE -> WAL` journal transition on
/// a brand-new database file).
fn apply_connection_pragmas(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;

    const MAX_WAL_RETRIES: usize = 100;
    for attempt in 0..MAX_WAL_RETRIES {
        match conn.execute_batch("PRAGMA journal_mode = WAL;") {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && attempt + 1 < MAX_WAL_RETRIES =>
            {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(err) => return Err(err.into()),
        }
    }

    conn.execute_batch(POST_WAL_PRAGMAS)?;
    Ok(())
}

/// Fixed-size pool of read-only SQLite connections for concurrent WAL reads.
///
/// Checkout starts at a round-robin slot and scans for an uncontended
/// connection via `try_lock` before falling back to a blocking `lock`, so a
/// single slow FTS5 or vector scan does not stall fast sidebar/tree reads.
struct ReadPool {
    conns: Vec<Mutex<Connection>>,
    next: AtomicUsize,
}

impl ReadPool {
    fn open(path: &Path, size: usize) -> StoreResult<Self> {
        let count = size.max(1);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conns = Vec::with_capacity(count);
        for _ in 0..count {
            let conn = Connection::open_with_flags(path, flags)?;
            conn.execute_batch(READ_ONLY_PRAGMAS)?;
            conns.push(Mutex::new(conn));
        }
        Ok(Self {
            conns,
            next: AtomicUsize::new(0),
        })
    }

    fn len(&self) -> usize {
        self.conns.len()
    }

    fn checkout(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        let len = self.conns.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            match self.conns[idx].try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(StoreError::LockPoisoned),
            }
        }
        self.conns[start]
            .lock()
            .map_err(|_| StoreError::LockPoisoned)
    }
}

/// Setting flag recording that built-in presets were seeded once.
const SEED_PRESETS_FLAG: &str = "seed.builtin_presets.v1";
/// Setting flag recording that default provider configs were seeded once.
const SEED_PROVIDERS_FLAG: &str = "seed.default_providers.v1";
/// Setting flag recording that built-in `/` prompt templates were seeded once.
const SEED_PROMPT_TEMPLATES_FLAG: &str = "seed.prompt_templates.v1";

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
    read_pool: Option<ReadPool>,
    secrets: Arc<dyn SecretStore>,
    /// Serializes changes to MCP servers, which span SQLite and the secret store.
    /// Always taken before `conn`, and the only lock of this type that may be
    /// held while the OS keychain waits for the user.
    pub(crate) mcp_change_lock: Mutex<()>,
    path: Option<PathBuf>,
    load_tree_calls: AtomicU64,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("read_pool_size", &self.read_pool_size())
            .finish()
    }
}

/// Returns the default database location (`<data dir>/shale/shale.db`).
///
/// Returns `None` when the platform exposes no per-user data directory.
#[must_use]
pub fn default_db_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("shale").join("shale.db"))
}

impl Store {
    /// Opens (creating if needed) the database at `path` and migrates it.
    ///
    /// The special path `:memory:` opens a private in-memory database.
    /// On Unix, parent directories are hardened to `0o700`, the database file
    /// and any WAL/SHM sidecars are hardened to `0o600`, and symlink targets
    /// are rejected.
    pub fn open(path: impl AsRef<Path>, secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        let path = path.as_ref();
        if path.as_os_str() == ":memory:" {
            return Self::open_in_memory(secrets);
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_dir(parent)?;
        }
        reject_symlink_or_non_file(path)?;
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            reject_symlink_or_non_file(&sidecar_path(path, suffix))?;
        }
        #[cfg(unix)]
        prepare_private_db_file(path)?;

        let conn = Connection::open(path)?;
        let store = Self::init(conn, secrets, Some(path.to_path_buf()))?;
        #[cfg(unix)]
        tighten_db_and_sidecar_permissions(path)?;
        Ok(store)
    }

    /// Opens a private in-memory database (tests and headless tooling).
    pub fn open_in_memory(secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        Self::init(Connection::open_in_memory()?, secrets, None)
    }

    /// Opens the database at [`default_db_path`].
    pub fn open_default(secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        let path = default_db_path().ok_or_else(|| {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no per-user data directory available on this platform",
            ))
        })?;
        Self::open(path, secrets)
    }

    fn init(
        mut conn: Connection,
        secrets: Arc<dyn SecretStore>,
        path: Option<PathBuf>,
    ) -> StoreResult<Self> {
        apply_connection_pragmas(&conn)?;
        migrations::run(&mut conn)?;
        let read_pool = match &path {
            Some(db_path) => Some(ReadPool::open(db_path, READ_POOL_SIZE)?),
            None => None,
        };
        let store = Self {
            conn: Mutex::new(conn),
            read_pool,
            secrets,
            mcp_change_lock: Mutex::new(()),
            path,
            load_tree_calls: AtomicU64::new(0),
        };
        store.seed_defaults()?;
        Ok(store)
    }

    /// Filesystem path of the database, or `None` for in-memory stores.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Number of dedicated read-only WAL connections in the read pool (`0` for
    /// in-memory stores, which fall back to the primary connection).
    #[must_use]
    pub fn read_pool_size(&self) -> usize {
        self.read_pool.as_ref().map_or(0, ReadPool::len)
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

    fn lock(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::LockPoisoned)
    }

    /// Runs `f` with exclusive access to the primary (writer) connection.
    pub(crate) fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut guard = self.lock()?;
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
            let guard = pool.checkout()?;
            f(&guard)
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
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Seeds built-in presets and default provider configs exactly once.
    ///
    /// A flag in `app_settings` records completion so presets or providers the
    /// user later deletes are never resurrected. Each flag is re-checked inside
    /// a `BEGIN IMMEDIATE` transaction so concurrent first-run opens never race.
    fn seed_defaults(&self) -> StoreResult<()> {
        if self.get_setting(SEED_PRESETS_FLAG)?.is_none() {
            self.with_tx(|tx| {
                if crate::repo::get_setting_tx(tx, SEED_PRESETS_FLAG)?.is_some() {
                    return Ok(());
                }
                for (idx, preset) in shale_core::builtin_presets().iter().enumerate() {
                    crate::repo::upsert_preset_tx(tx, preset, idx as i64)?;
                }
                crate::repo::set_setting_tx(tx, SEED_PRESETS_FLAG, "1")
            })?;
        }
        if self.get_setting(SEED_PROVIDERS_FLAG)?.is_none() {
            self.with_tx(|tx| {
                if crate::repo::get_setting_tx(tx, SEED_PROVIDERS_FLAG)?.is_some() {
                    return Ok(());
                }
                for (idx, cfg) in shale_core::ProviderConfig::default_configs()
                    .iter()
                    .enumerate()
                {
                    crate::repo::upsert_provider_config_tx(tx, cfg, idx as i64)?;
                }
                crate::repo::set_setting_tx(tx, SEED_PROVIDERS_FLAG, "1")
            })?;
        }
        if self.get_setting(SEED_PROMPT_TEMPLATES_FLAG)?.is_none() {
            self.with_tx(|tx| {
                if crate::repo::get_setting_tx(tx, SEED_PROMPT_TEMPLATES_FLAG)?.is_some() {
                    return Ok(());
                }
                for template in shale_core::builtin_prompt_templates() {
                    crate::repo::upsert_prompt_template_tx(tx, &template)?;
                }
                crate::repo::set_setting_tx(tx, SEED_PROMPT_TEMPLATES_FLAG, "1")
            })?;
        }
        Ok(())
    }

    /// Creates a quiescent, compacted, integrity-verified SQLite backup at `dest`
    /// using `VACUUM INTO ?1`.
    ///
    /// Unlike copying `shale.db` directly, `VACUUM INTO` safely captures all
    /// committed WAL frames (including uncheckpointed ones) into a standalone
    /// database file without interrupting concurrent readers.
    ///
    /// Security and durability guarantees:
    /// - Refuses symlink and non-regular destinations, the active database path
    ///   and all of its SQLite sidecar paths (`-wal`, `-shm`, `-journal`), and
    ///   destinations with unrelated existing SQLite sidecars (both before
    ///   staging and immediately prior to the final atomic rename).
    /// - Preserves permissions on existing parent directories while staging
    ///   inside a newly created private sibling directory (`0o700` on Unix) so
    ///   no partial or world-readable file is ever visible at `dest`.
    /// - Sets owner-only `0o600` permissions on Unix and `sync_all()`s the file
    ///   before verification.
    /// - Runs [`verify_backup_file`] (standalone check, SQLite header check,
    ///   `PRAGMA quick_check(1)`, and Shale schema verification) before
    ///   atomically renaming into `dest`.
    pub fn backup_to_path(&self, dest: &Path) -> StoreResult<BackupReport> {
        self.backup_to_path_with_hook(dest, |_| Ok(()))
    }

    fn backup_to_path_with_hook<Hook>(
        &self,
        dest: &Path,
        before_rename_hook: Hook,
    ) -> StoreResult<BackupReport>
    where
        Hook: FnMut(&Path) -> StoreResult<()>,
    {
        backup_with_vacuum_fn(
            self.path(),
            dest,
            |_staging_dir, tmp_db_path| {
                let tmp_db_str = path_to_utf8_str(tmp_db_path, "backup staging")?;
                self.with_conn(|conn| {
                    conn.execute("VACUUM INTO ?1", rusqlite::params![tmp_db_str])?;
                    Ok(())
                })
            },
            before_rename_hook,
        )
    }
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

/// Summary returned by [`restore_database_from_backup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Source backup path that was verified and restored.
    pub source_backup: PathBuf,
    /// Target database path where the verified backup was installed.
    pub target_db: PathBuf,
    /// Safety backup path where the previous database (and any SQLite sidecars)
    /// were moved prior to replacement, or `None` if no previous database existed.
    pub previous_db_backup: Option<PathBuf>,
    /// Size of the restored database file in bytes.
    pub bytes: u64,
    /// Shale schema version recorded in the restored database.
    pub schema_version: i64,
}

struct StagingDirGuard {
    dir: PathBuf,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn path_to_utf8_str<'a>(path: &'a Path, label: &str) -> StoreResult<&'a str> {
    path.to_str().ok_or_else(|| {
        StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} path is not valid UTF-8: {}", path.display()),
        ))
    })
}

fn validate_backup_or_target_path<'a>(path: &'a Path, label: &str) -> StoreResult<&'a Path> {
    if path.as_os_str().is_empty() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} path must not be empty"),
        )));
    }
    if path.as_os_str() == ":memory:" {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} must be a filesystem path, not `:memory:`"),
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
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {label} path: {}", path.display()),
        )));
    }
    let file_name = path.file_name().ok_or_else(|| {
        StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} has no filename: {}", path.display()),
        ))
    })?;
    if file_name.is_empty() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} filename must not be empty"),
        )));
    }

    Ok(path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new(".")))
}

/// Ensures `parent` exists as a directory without altering permissions on an
/// already-existing directory. Missing directories are created with owner-only
/// `0o700` mode on Unix.
fn ensure_parent_dir_preserving_existing_mode(parent: &Path, label: &str) -> StoreResult<()> {
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if !parent.is_dir() && !meta.is_dir() {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "{label} parent path is not a directory: {}",
                        parent.display()
                    ),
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
            #[cfg(not(unix))]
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
    #[cfg(not(unix))]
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
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to use {label} `{}` because SQLite sidecar `{}` exists",
                        path.display(),
                        candidate.display()
                    ),
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
    }
    Ok(())
}

fn validate_backup_destination(source_path: Option<&Path>, dest: &Path) -> StoreResult<()> {
    reject_symlink_or_non_file(dest)?;

    if let Some(src) = source_path {
        for live_component in db_and_sidecar_paths(src) {
            if same_path_or_file(&live_component, dest) {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to back up database onto its active database or sidecar path: {}",
                        dest.display()
                    ),
                )));
            }
        }
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            if same_path_or_file(src, &sidecar_path(dest, suffix)) {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to write backup to `{}` because its sidecar path collides with source database `{}`",
                        dest.display(),
                        src.display()
                    ),
                )));
            }
        }
    }

    reject_existing_sidecars(dest, "backup destination")?;
    Ok(())
}

fn reject_source_target_overlap(source: &Path, target: &Path) -> StoreResult<()> {
    for target_component in db_and_sidecar_paths(target) {
        if same_path_or_file(source, &target_component) {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "backup path `{}` refers to the target database or one of its SQLite sidecars (`{}`)",
                    source.display(),
                    target_component.display()
                ),
            )));
        }
    }
    for source_component in db_and_sidecar_paths(source) {
        if same_path_or_file(&source_component, target) {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "target database path `{}` refers to the backup or one of its SQLite sidecars (`{}`)",
                    target.display(),
                    source_component.display()
                ),
            )));
        }
    }
    Ok(())
}

fn has_any_sqlite_sidecar(db_path: &Path) -> StoreResult<bool> {
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let candidate = sidecar_path(db_path, suffix);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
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
        opts.custom_flags(o_nofollow_flag());
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to read non-regular file: {}", path.display()),
        )));
    }
    Ok(file)
}

fn copy_regular_file_private(src_path: &Path, dst_path: &Path) -> StoreResult<()> {
    let mut src = open_regular_readonly_nofollow(src_path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(o_nofollow_flag());
    }
    let mut dst = opts.open(dst_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dst.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    std::io::copy(&mut src, &mut dst)?;
    dst.flush()?;
    Ok(())
}

fn validate_sqlite_file_header(path: &Path, label: &str) -> StoreResult<u64> {
    if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {label} path: {}", path.display()),
        )));
    }

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open symlink {label} path: {}", path.display()),
        )));
    }
    if !meta.file_type().is_file() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open non-regular {label}: {}", path.display()),
        )));
    }

    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(path, suffix))?;
    }

    let bytes = meta.len();
    if bytes < SQLITE_HEADER_MAGIC.len() as u64 {
        return Err(StoreError::corrupt(
            "backup_header",
            format!("{label} is too small to be a valid SQLite 3 database ({bytes} bytes)"),
        ));
    }

    let mut file = open_regular_readonly_nofollow(path)?;
    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    if &header != SQLITE_HEADER_MAGIC {
        return Err(StoreError::corrupt(
            "backup_header",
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
    let schema_version = migrations::current_version(conn)?;
    let latest = migrations::latest_version();
    if schema_version <= 0 {
        return Err(StoreError::corrupt(
            "backup_schema",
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
                "backup_schema",
                format!("database is missing required Shale table `{required_table}`"),
            ));
        }
    }

    Ok(schema_version)
}

fn is_readonly_recovery_sqlite_error(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen
            )
    )
}

/// Validates a Shale SQLite database (optionally running `PRAGMA quick_check(1)`)
/// and writes a compacted standalone snapshot into `staged_out_path` via
/// `VACUUM INTO`, without ever modifying `source_db` or its sidecars.
///
/// When `source_db` has uncheckpointed WAL or hot-journal sidecars and no live
/// process holds `-shm` open, SQLite's read-only open rejects WAL/journal
/// recovery (`SQLITE_READONLY`). In that case, `source_db` and its regular
/// sidecars are copied into a private subdirectory under `staging_dir` so
/// SQLite can recover every committed WAL/journal page before `VACUUM INTO`,
/// leaving the original source files completely untouched.
fn snapshot_validated_shale_db_into(
    source_db: &Path,
    staging_dir: &Path,
    staged_out_path: &Path,
    run_source_quick_check: bool,
) -> StoreResult<i64> {
    let staged_out_str = path_to_utf8_str(staged_out_path, "staging output")?;

    let validate_and_vacuum = |conn: &Connection| -> StoreResult<i64> {
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        if run_source_quick_check {
            quick_check_on_conn(conn)?;
        }
        let schema_version = validate_shale_schema_on_conn(conn)?;
        conn.execute("VACUUM INTO ?1", rusqlite::params![staged_out_str])?;
        Ok(schema_version)
    };

    let readonly_attempt = (|| -> StoreResult<i64> {
        let conn = Connection::open_with_flags(
            source_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        validate_and_vacuum(&conn)
    })();

    match readonly_attempt {
        Ok(version) => Ok(version),
        Err(err)
            if is_readonly_recovery_sqlite_error(&err) && has_any_sqlite_sidecar(source_db)? =>
        {
            // Remove any partial output from the read-only attempt before retrying
            // via a private recovery copy inside `staging_dir`.
            let _ = std::fs::remove_file(staged_out_path);

            let recovery_dir = staging_dir.join("source_recovery");
            create_private_temp_dir(&recovery_dir)?;
            let recovery_db = recovery_dir.join("source.db");
            copy_regular_file_private(source_db, &recovery_db)?;

            for suffix in SQLITE_SIDECAR_SUFFIXES {
                let src_sidecar = sidecar_path(source_db, suffix);
                match std::fs::symlink_metadata(&src_sidecar) {
                    Ok(meta) if meta.file_type().is_file() => {
                        let dst_sidecar = sidecar_path(&recovery_db, suffix);
                        copy_regular_file_private(&src_sidecar, &dst_sidecar)?;
                    }
                    Ok(_) => {
                        return Err(StoreError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!(
                                "refusing to read non-regular SQLite sidecar: {}",
                                src_sidecar.display()
                            ),
                        )));
                    }
                    Err(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(io_err) => return Err(StoreError::Io(io_err)),
                }
            }

            let conn = Connection::open_with_flags(
                &recovery_db,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            validate_and_vacuum(&conn)
        }
        Err(err) => Err(err),
    }
}

fn backup_with_vacuum_fn<F, Hook>(
    source_path: Option<&Path>,
    dest: &Path,
    run_vacuum: F,
    mut before_rename_hook: Hook,
) -> StoreResult<BackupReport>
where
    F: FnOnce(&Path, &Path) -> StoreResult<()>,
    Hook: FnMut(&Path) -> StoreResult<()>,
{
    let parent = validate_backup_or_target_path(dest, "backup destination")?;
    validate_backup_destination(source_path, dest)?;
    ensure_parent_dir_preserving_existing_mode(parent, "backup")?;

    // Stage inside a private 0o700 sibling directory so SQLite's VACUUM INTO
    // never exposes a world-readable temporary file on multi-user systems,
    // while staying on the same filesystem for atomic rename into `dest` and
    // preserving permissions on existing parent directories.
    let staging_dir = parent.join(format!(".shale-backup-{}.d", uuid::Uuid::now_v7()));
    create_private_temp_dir(&staging_dir)?;
    let _staging_guard = StagingDirGuard {
        dir: staging_dir.clone(),
    };

    let tmp_db_path = staging_dir.join("backup.db");
    run_vacuum(&staging_dir, &tmp_db_path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_db_path, std::fs::Permissions::from_mode(0o600))?;
    }

    // Flush the newly written standalone backup before verification and rename.
    {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp_db_path)?;
        file.sync_all()?;
    }

    let verified = verify_backup_file(&tmp_db_path)?;

    before_rename_hook(dest)?;

    // Re-check destination immediately before atomic rename to reject symlink,
    // live-sidecar, and unrelated-sidecar races.
    validate_backup_destination(source_path, dest)?;
    std::fs::rename(&tmp_db_path, dest)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::symlink_metadata(dest)
            && meta.file_type().is_file()
            && (meta.permissions().mode() & 0o777) != 0o600
        {
            std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600))?;
        }
    }

    Ok(BackupReport {
        destination: dest.to_path_buf(),
        bytes: verified.bytes,
        schema_version: verified.schema_version,
    })
}

/// Creates a quiescent, compacted, integrity-verified standalone SQLite backup
/// of an existing Shale database file at `source_db` into `dest` without ever
/// opening `source_db` read-write, running migrations, or seeding defaults.
///
/// Rejects nonexistent, empty, non-SQLite, corrupt, or non-Shale SQLite files
/// without modifying their contents, and rejects live SQLite sidecar paths or
/// destinations with unrelated existing sidecars both before staging and
/// immediately prior to replacement.
pub fn backup_database_file(source_db: &Path, dest: &Path) -> StoreResult<BackupReport> {
    backup_database_file_with_hook(source_db, dest, |_| Ok(()))
}

fn backup_database_file_with_hook<Hook>(
    source_db: &Path,
    dest: &Path,
    before_rename_hook: Hook,
) -> StoreResult<BackupReport>
where
    Hook: FnMut(&Path) -> StoreResult<()>,
{
    let _source_parent = validate_backup_or_target_path(source_db, "backup source database")?;
    let _dest_parent = validate_backup_or_target_path(dest, "backup destination")?;
    validate_backup_destination(Some(source_db), dest)?;
    validate_sqlite_file_header(source_db, "backup source database")?;

    // Fast-fail empty/unrelated/future-schema standalone files before creating
    // destination parent directories or staging directories.
    if !has_any_sqlite_sidecar(source_db)? {
        let conn = Connection::open_with_flags(
            source_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
        validate_shale_schema_on_conn(&conn)?;
    }

    backup_with_vacuum_fn(
        Some(source_db),
        dest,
        |staging_dir, tmp_db_path| {
            snapshot_validated_shale_db_into(source_db, staging_dir, tmp_db_path, true)?;
            Ok(())
        },
        before_rename_hook,
    )
}

/// Verifies that `path` is a standalone, regular, non-symlink, structurally
/// intact Shale SQLite 3 backup file.
///
/// Validation checks:
/// 1. `path` exists, is a regular file, and is not a symlink (`O_NOFOLLOW` on Unix).
/// 2. No SQLite `-wal`, `-shm`, or `-journal` sidecars exist beside `path`
///    (guaranteeing all committed data resides in the single standalone file).
/// 3. The 16-byte SQLite 3 magic header (`SQLite format 3\0`) is present.
/// 4. `PRAGMA quick_check(1)` passes on a read-only SQLite connection.
/// 5. The database contains Shale's `schema_migrations` table at a supported
///    schema version (and core `conversations`/`messages` tables).
pub fn verify_backup_file(path: &Path) -> StoreResult<BackupReport> {
    let bytes = validate_sqlite_file_header(path, "backup file")?;
    reject_existing_sidecars(path, "standalone backup file")?;

    crate::integrity::quick_check_readonly_path(path, None)?;

    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
    let schema_version = validate_shale_schema_on_conn(&conn)?;

    Ok(BackupReport {
        destination: path.to_path_buf(),
        bytes,
        schema_version,
    })
}

fn pre_restore_candidate_free(candidate: &Path) -> bool {
    db_and_sidecar_paths(candidate)
        .iter()
        .all(|p| std::fs::symlink_metadata(p).is_err())
}

fn next_pre_restore_backup_path(target_db_path: &Path) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut candidate = sidecar_path(target_db_path, &format!(".pre-restore.{stamp}"));
    let mut counter: u32 = 1;
    while !pre_restore_candidate_free(&candidate) {
        candidate = sidecar_path(target_db_path, &format!(".pre-restore.{stamp}.{counter}"));
        counter = counter.saturating_add(1);
    }
    candidate
}

fn rollback_moved_components<F>(
    moved_components: &[(PathBuf, PathBuf)],
    rename_fn: &mut F,
    primary_err: StoreError,
) -> StoreError
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let mut rollback_errors = Vec::new();
    for (orig_path, moved_path) in moved_components.iter().rev() {
        if let Err(err) = rename_fn(moved_path, orig_path) {
            rollback_errors.push(format!(
                "{} -> {}: {err}",
                moved_path.display(),
                orig_path.display()
            ));
        }
    }
    if rollback_errors.is_empty() {
        primary_err
    } else {
        StoreError::Io(std::io::Error::other(format!(
            "{primary_err}; rollback of moved database components failed: {}",
            rollback_errors.join("; ")
        )))
    }
}

/// Safely verifies `backup_path` and restores it into `target_db_path`.
///
/// Callers must ensure no live [`Store`] or other process holds open handles to
/// `target_db_path` while restoring.
///
/// Guarantees:
/// - Refuses symlinks and non-regular files for `backup_path`,
///   `target_db_path`, and any `-wal`/`-shm`/`-journal` sidecars, as well as
///   source/target path collisions across main files and sidecars.
/// - Preserves permissions on existing parent directories; stages inside a
///   newly created private `0o700` sibling directory on Unix.
/// - Snapshots `backup_path` through SQLite (`VACUUM INTO`) so restoring a
///   database with committed WAL frames (such as a `.pre-restore.<UTC>` safety
///   backup) preserves every committed row without modifying `backup_path`,
///   and verifies both the source and the standalone staged snapshot with
///   `PRAGMA quick_check(1)` and Shale schema checks before touching
///   `target_db_path`.
/// - Moves any existing `target_db_path` and all of its sidecars to a
///   timestamped `.pre-restore.<UTC>` sibling safety backup before atomic
///   rename; if any sidecar move or the final rename fails, rolls back every
///   moved component without deleting originals and surfaces any rollback
///   errors.
pub fn restore_database_from_backup(
    backup_path: &Path,
    target_db_path: &Path,
) -> StoreResult<RestoreReport> {
    restore_database_from_backup_with_rename(backup_path, target_db_path, |src, dst| {
        std::fs::rename(src, dst)
    })
}

fn restore_database_from_backup_with_rename<F>(
    backup_path: &Path,
    target_db_path: &Path,
    mut rename_fn: F,
) -> StoreResult<RestoreReport>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let _backup_parent = validate_backup_or_target_path(backup_path, "restore backup source")?;
    let target_parent = validate_backup_or_target_path(target_db_path, "restore target database")?;

    reject_source_target_overlap(backup_path, target_db_path)?;
    validate_sqlite_file_header(backup_path, "backup file")?;

    reject_symlink_or_non_file(target_db_path)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(target_db_path, suffix))?;
    }

    // Fast-fail standalone corrupt/non-Shale inputs before creating target
    // parent or staging directories.
    if !has_any_sqlite_sidecar(backup_path)? {
        verify_backup_file(backup_path)?;
    }

    ensure_parent_dir_preserving_existing_mode(target_parent, "restore target")?;

    let staging_dir = target_parent.join(format!(".shale-restore-{}.d", uuid::Uuid::now_v7()));
    create_private_temp_dir(&staging_dir)?;
    let _staging_guard = StagingDirGuard {
        dir: staging_dir.clone(),
    };

    let staged_path = staging_dir.join("restore.db");

    // Snapshot the backup through SQLite (`VACUUM INTO`) into the private
    // staging directory so committed WAL frames (e.g. from a `.pre-restore.*`
    // safety backup) are preserved in full rather than silently dropped by a
    // raw main-file copy, while leaving `backup_path` untouched.
    snapshot_validated_shale_db_into(backup_path, &staging_dir, &staged_path, true)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o600))?;
    }

    {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staged_path)?;
        file.sync_all()?;
    }

    // Re-verify the exact standalone staged bytes that will replace `target_db_path`.
    let _staged_verified = verify_backup_file(&staged_path)?;

    // Re-check target and sidecar safety right before moving the live database.
    reject_source_target_overlap(backup_path, target_db_path)?;
    reject_symlink_or_non_file(target_db_path)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(target_db_path, suffix))?;
    }

    // Safely move any existing target database (plus all of its sidecars) aside
    // before installing the restored database. Every moved component is tracked
    // so any failure rolls back completely without deleting original files.
    let mut moved_components: Vec<(PathBuf, PathBuf)> = Vec::new();
    let previous_db_backup = match std::fs::symlink_metadata(target_db_path) {
        Ok(meta) if meta.file_type().is_file() => {
            let safety_backup = next_pre_restore_backup_path(target_db_path);
            rename_fn(target_db_path, &safety_backup)?;
            moved_components.push((target_db_path.to_path_buf(), safety_backup.clone()));

            for suffix in SQLITE_SIDECAR_SUFFIXES {
                let src = sidecar_path(target_db_path, suffix);
                match std::fs::symlink_metadata(&src) {
                    Ok(sidecar_meta) if sidecar_meta.file_type().is_file() => {
                        let dst = sidecar_path(&safety_backup, suffix);
                        if let Err(err) = rename_fn(&src, &dst) {
                            return Err(rollback_moved_components(
                                &moved_components,
                                &mut rename_fn,
                                StoreError::Io(err),
                            ));
                        }
                        moved_components.push((src, dst));
                    }
                    Ok(_) => {
                        let err = StoreError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("refusing to touch non-regular sidecar: {}", src.display()),
                        ));
                        return Err(rollback_moved_components(
                            &moved_components,
                            &mut rename_fn,
                            err,
                        ));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(rollback_moved_components(
                            &moved_components,
                            &mut rename_fn,
                            StoreError::Io(e),
                        ));
                    }
                }
            }
            Some(safety_backup)
        }
        Ok(_) => {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "refusing to restore over symlink or non-regular file: {}",
                    target_db_path.display()
                ),
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            for suffix in SQLITE_SIDECAR_SUFFIXES {
                let stale = sidecar_path(target_db_path, suffix);
                match std::fs::symlink_metadata(&stale) {
                    Ok(sidecar_meta) if sidecar_meta.file_type().is_file() => {
                        std::fs::remove_file(&stale)?;
                    }
                    Ok(_) => {
                        return Err(StoreError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("refusing to touch non-regular sidecar: {}", stale.display()),
                        )));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(StoreError::Io(err)),
                }
            }
            None
        }
        Err(e) => return Err(StoreError::Io(e)),
    };

    // Atomically install the verified staged copy as `target_db_path`.
    if let Err(rename_err) = rename_fn(&staged_path, target_db_path) {
        return Err(rollback_moved_components(
            &moved_components,
            &mut rename_fn,
            StoreError::Io(rename_err),
        ));
    }

    #[cfg(unix)]
    tighten_db_and_sidecar_permissions(target_db_path)?;

    let final_verified = verify_backup_file(target_db_path)?;
    Ok(RestoreReport {
        source_backup: backup_path.to_path_buf(),
        target_db: target_db_path.to_path_buf(),
        previous_db_backup,
        bytes: final_verified.bytes,
        schema_version: final_verified.schema_version,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use shale_core::{Conversation, Message, MessageStatus, ProviderKind, TokenUsage};
    use tempfile::tempdir;

    use super::{Store, is_name_taken, write_private_temp_sibling};
    use crate::MemorySecretStore;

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

            let mut tmp = write_private_temp_sibling(&free, b"export").unwrap();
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
        }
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
        assert_eq!(store.search_messages("in-memory", 5).unwrap().0.len(), 1);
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

    /// Helper that produces a quiescent on-disk database at `target_db` whose
    /// main file has the checkpointed schema + `checkpointed_msg`, while
    /// `wal_only_msgs` live exclusively in `target_db-wal` (alongside `-shm`).
    fn create_quiescent_db_with_wal_only_rows(
        dir: &std::path::Path,
        target_db: &std::path::Path,
    ) -> (
        shale_core::ConversationId,
        shale_core::MessageId,
        Vec<shale_core::MessageId>,
    ) {
        let seed_db = dir.join("seed_wal_source.db");
        let store = Store::open(&seed_db, Arc::new(MemorySecretStore::new())).unwrap();
        let conv = Conversation::new("WAL State Rollback Thread");
        store.create_conversation(&conv).unwrap();
        let checkpointed_msg = Message::user(conv.id, None, "checkpointed_baseline_message");
        store.insert_message(&checkpointed_msg).unwrap();
        crate::integrity::checkpoint_store_wal(&store).unwrap();

        let pinner = rusqlite::Connection::open_with_flags(
            &seed_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        pinner
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM conversations;")
            .unwrap();

        let mut wal_only_ids = Vec::new();
        for i in 0..5 {
            let msg = Message::user(conv.id, None, format!("uncheckpointed_wal_only_row_{i}"));
            wal_only_ids.push(msg.id);
            store.insert_message(&msg).unwrap();
        }

        let seed_wal = super::sidecar_path(&seed_db, "-wal");
        let seed_shm = super::sidecar_path(&seed_db, "-shm");
        assert!(
            std::fs::metadata(&seed_wal).unwrap().len() > 0,
            "expected non-empty -wal before snapshotting quiescent WAL state"
        );

        std::fs::copy(&seed_db, target_db).unwrap();
        std::fs::copy(&seed_wal, super::sidecar_path(target_db, "-wal")).unwrap();
        if seed_shm.exists() {
            std::fs::copy(&seed_shm, super::sidecar_path(target_db, "-shm")).unwrap();
        }

        pinner.execute_batch("COMMIT;").unwrap();
        drop(pinner);
        drop(store);

        (conv.id, checkpointed_msg.id, wal_only_ids)
    }

    #[test]
    fn restore_wal_move_failure_rolls_back_and_preserves_all_rows() {
        let dir = tempdir().unwrap();
        let target_db = dir.path().join("live.db");
        let backup_db = dir.path().join("replacement.db");

        // Create a valid replacement backup.
        {
            let replacement = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
            let conv = Conversation::new("Replacement");
            replacement.create_conversation(&conv).unwrap();
            replacement
                .insert_message(&Message::user(conv.id, None, "replacement_only"))
                .unwrap();
            replacement.backup_to_path(&backup_db).unwrap();
        }

        let (conv_id, checkpointed_id, wal_only_ids) =
            create_quiescent_db_with_wal_only_rows(dir.path(), &target_db);
        let target_wal = super::sidecar_path(&target_db, "-wal");

        let mut injected = false;
        let err =
            super::restore_database_from_backup_with_rename(&backup_db, &target_db, |src, dst| {
                if src == target_wal {
                    injected = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected wal sidecar rename failure",
                    ));
                }
                std::fs::rename(src, dst)
            })
            .expect_err("WAL sidecar rename failure must fail restore");
        assert!(injected, "fault injection must have triggered on -wal move");
        assert!(
            err.to_string()
                .contains("injected wal sidecar rename failure")
        );

        // Main DB and WAL must be restored to their original paths with no leftover safety backup.
        assert!(target_db.exists(), "original target DB must be rolled back");
        assert!(
            target_wal.exists(),
            "original -wal must not be deleted on rename error"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".pre-restore."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "rolled-back pre-restore files must not remain"
        );

        // Reopening the original database must recover every checkpointed and WAL-only row.
        let reopened = Store::open(&target_db, Arc::new(MemorySecretStore::new())).unwrap();
        assert!(reopened.conversation_exists(conv_id).unwrap());
        assert_eq!(
            reopened.get_message(checkpointed_id).unwrap().content,
            "checkpointed_baseline_message"
        );
        for (i, id) in wal_only_ids.iter().enumerate() {
            assert_eq!(
                reopened.get_message(*id).unwrap().content,
                format!("uncheckpointed_wal_only_row_{i}")
            );
        }
    }

    #[test]
    fn restore_shm_move_failure_rolls_back_main_and_wal_with_all_rows() {
        let dir = tempdir().unwrap();
        let target_db = dir.path().join("live_shm.db");
        let backup_db = dir.path().join("replacement.db");

        {
            let replacement = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
            replacement.backup_to_path(&backup_db).unwrap();
        }

        let (_conv_id, checkpointed_id, wal_only_ids) =
            create_quiescent_db_with_wal_only_rows(dir.path(), &target_db);
        let target_shm = super::sidecar_path(&target_db, "-shm");
        assert!(target_shm.exists(), "expected -shm sidecar for injection");

        let err =
            super::restore_database_from_backup_with_rename(&backup_db, &target_db, |src, dst| {
                if src == target_shm {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected shm move failure",
                    ));
                }
                std::fs::rename(src, dst)
            })
            .expect_err("-shm move failure must fail restore");
        assert!(err.to_string().contains("injected shm move failure"));

        let reopened = Store::open(&target_db, Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(
            reopened.get_message(checkpointed_id).unwrap().content,
            "checkpointed_baseline_message"
        );
        for (i, id) in wal_only_ids.iter().enumerate() {
            assert_eq!(
                reopened.get_message(*id).unwrap().content,
                format!("uncheckpointed_wal_only_row_{i}")
            );
        }
    }

    #[test]
    fn restore_sidecar_move_and_rollback_failure_surfaces_both_errors() {
        let dir = tempdir().unwrap();
        let target_db = dir.path().join("live_rollback_err.db");
        let backup_db = dir.path().join("replacement.db");

        {
            let replacement = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
            replacement.backup_to_path(&backup_db).unwrap();
        }

        let (_conv_id, _checkpointed_id, _wal_only_ids) =
            create_quiescent_db_with_wal_only_rows(dir.path(), &target_db);
        let target_wal = super::sidecar_path(&target_db, "-wal");

        let err =
            super::restore_database_from_backup_with_rename(&backup_db, &target_db, |src, dst| {
                if src == target_wal {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected wal move error",
                    ));
                }
                if dst == target_db
                    && src
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().contains(".pre-restore."))
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected rollback error",
                    ));
                }
                std::fs::rename(src, dst)
            })
            .expect_err("failing move + failing rollback must return error");
        let msg = err.to_string();
        assert!(
            msg.contains("injected wal move error"),
            "missing primary error in: {msg}"
        );
        assert!(
            msg.contains("rollback of moved database components failed"),
            "missing rollback header in: {msg}"
        );
        assert!(
            msg.contains("injected rollback error"),
            "missing rollback detail in: {msg}"
        );
    }

    #[test]
    fn restore_final_install_failure_rolls_back_and_surfaces_rollback_error() {
        let dir = tempdir().unwrap();
        let target_db = dir.path().join("live_final_fail.db");
        let backup_db = dir.path().join("replacement.db");

        {
            let replacement = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
            replacement.backup_to_path(&backup_db).unwrap();
        }

        let (_conv_id, checkpointed_id, wal_only_ids) =
            create_quiescent_db_with_wal_only_rows(dir.path(), &target_db);

        // 1. Final rename fails -> rollback succeeds and recovers all rows.
        let err =
            super::restore_database_from_backup_with_rename(&backup_db, &target_db, |src, dst| {
                if dst == target_db && src.file_name().is_some_and(|n| n == "restore.db") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected final install rename failure",
                    ));
                }
                std::fs::rename(src, dst)
            })
            .expect_err("final rename failure must fail restore");
        assert!(
            err.to_string()
                .contains("injected final install rename failure")
        );

        let reopened = Store::open(&target_db, Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(
            reopened.get_message(checkpointed_id).unwrap().content,
            "checkpointed_baseline_message"
        );
        for (i, id) in wal_only_ids.iter().enumerate() {
            assert_eq!(
                reopened.get_message(*id).unwrap().content,
                format!("uncheckpointed_wal_only_row_{i}")
            );
        }
        drop(reopened);

        // 2. Final rename fails AND rollback of a moved sidecar also fails -> both errors surfaced.
        let target_db2 = dir.path().join("live_final_rollback_fail.db");
        create_quiescent_db_with_wal_only_rows(dir.path(), &target_db2);
        let target2_wal = super::sidecar_path(&target_db2, "-wal");
        let err =
            super::restore_database_from_backup_with_rename(&backup_db, &target_db2, |src, dst| {
                if dst == target_db2 && src.file_name().is_some_and(|n| n == "restore.db") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected final install failure",
                    ));
                }
                if dst == target2_wal {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected wal rollback failure",
                    ));
                }
                std::fs::rename(src, dst)
            })
            .expect_err("final install + wal rollback failure must return combined error");
        let msg = err.to_string();
        assert!(msg.contains("injected final install failure"), "got: {msg}");
        assert!(
            msg.contains("rollback of moved database components failed"),
            "got: {msg}"
        );
        assert!(msg.contains("injected wal rollback failure"), "got: {msg}");
    }

    #[test]
    fn backup_rechecks_unrelated_destination_sidecars_immediately_before_replacement() {
        let dir = tempdir().unwrap();
        let live_db = dir.path().join("live.db");
        let dest_db = dir.path().join("dest.db");
        std::fs::write(&dest_db, b"existing destination sentinel").unwrap();

        let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
        let err = store
            .backup_to_path_with_hook(&dest_db, |dest| {
                std::fs::write(super::sidecar_path(dest, "-wal"), b"raced wal sidecar")?;
                Ok(())
            })
            .expect_err("sidecar appearing before replacement must reject backup");
        assert!(matches!(err, crate::StoreError::Io(_)));
        assert_eq!(
            std::fs::read(&dest_db).unwrap(),
            b"existing destination sentinel"
        );

        // Clean up the raced sidecar and verify the same pre-replacement check on backup_database_file.
        std::fs::remove_file(super::sidecar_path(&dest_db, "-wal")).unwrap();
        drop(store);
        let err = super::backup_database_file_with_hook(&live_db, &dest_db, |dest| {
            std::fs::write(super::sidecar_path(dest, "-journal"), b"raced journal")?;
            Ok(())
        })
        .expect_err("journal appearing before replacement must reject backup_database_file");
        assert!(matches!(err, crate::StoreError::Io(_)));
        assert_eq!(
            std::fs::read(&dest_db).unwrap(),
            b"existing destination sentinel"
        );
    }
}
