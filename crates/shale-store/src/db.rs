//! Connection management: opening, pragmas, migrations, and first-run seeding.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use shale_core::SecretStore;

use crate::error::{StoreError, StoreResult};
use crate::migrations;

/// SQLite sidecar suffixes that may exist alongside the main database file.
const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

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
pub fn write_private_file_atomic(path: impl AsRef<Path>, contents: &[u8]) -> StoreResult<()> {
    let path = path.as_ref();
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

    struct TempGuard {
        path: PathBuf,
        armed: bool,
    }
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    let tmp_name = format!(".shale-export-{}.tmp", uuid::Uuid::now_v7());
    let tmp_path = parent.join(tmp_name);
    let mut guard = TempGuard {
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
    drop(file);

    // Re-check destination right before atomic rename to reject symlink races.
    reject_symlink_or_non_file(path)?;
    std::fs::rename(&tmp_path, path)?;
    guard.armed = false;
    Ok(())
}

/// File-size threshold below which a database uses the compact empty/small-DB
/// SQLite page-cache and mmap profile (4 MiB).
const SMALL_DB_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// File-size threshold above which a database uses the high-throughput large-DB
/// SQLite page-cache and mmap profile (32 MiB).
const LARGE_DB_MIN_BYTES: u64 = 32 * 1024 * 1024;

/// Upper bound on SQLite WAL retention after checkpoints (64 MiB).
const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;

/// Number of read-only SQLite connection slots in the lazy WAL read pool for
/// file-backed databases.
const READ_POOL_SIZE: usize = 4;

/// Adaptive SQLite per-connection memory pragma profile scaled to on-disk DB size.
///
/// Keeping cache and mmap ceilings bounded on empty and small workspaces avoids
/// pinning tens of MiB of SQLite page caches and virtual mmap tables across
/// idle connections while preserving high throughput on large multi-100k-row
/// databases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqliteMemoryProfile {
    /// Primary writer `PRAGMA cache_size` value (negative = KiB cap).
    pub writer_cache_size_kib: i64,
    /// Primary writer `PRAGMA mmap_size` in bytes (`0` disables mmap).
    pub writer_mmap_size_bytes: i64,
    /// Read-only pool connection `PRAGMA cache_size` value (negative = KiB cap).
    pub reader_cache_size_kib: i64,
    /// Read-only pool connection `PRAGMA mmap_size` in bytes (`0` disables mmap).
    pub reader_mmap_size_bytes: i64,
}

impl SqliteMemoryProfile {
    /// Selects a SQLite memory profile based on the combined DB + WAL byte size.
    #[must_use]
    pub const fn for_db_bytes(total_bytes: u64) -> Self {
        if total_bytes < SMALL_DB_MAX_BYTES {
            Self {
                writer_cache_size_kib: -2_000,
                writer_mmap_size_bytes: 0,
                reader_cache_size_kib: -2_000,
                reader_mmap_size_bytes: 0,
            }
        } else if total_bytes < LARGE_DB_MIN_BYTES {
            Self {
                writer_cache_size_kib: -8_000,
                writer_mmap_size_bytes: 33_554_432,
                reader_cache_size_kib: -8_000,
                reader_mmap_size_bytes: 33_554_432,
            }
        } else {
            Self {
                writer_cache_size_kib: -16_000,
                writer_mmap_size_bytes: 134_217_728,
                reader_cache_size_kib: -16_000,
                reader_mmap_size_bytes: 268_435_456,
            }
        }
    }

    /// Profile for private `:memory:` databases.
    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            writer_cache_size_kib: -4_000,
            writer_mmap_size_bytes: 0,
            reader_cache_size_kib: -4_000,
            reader_mmap_size_bytes: 0,
        }
    }

    /// Inspects the database file and WAL sidecar on disk and selects a profile.
    #[must_use]
    pub fn for_path(path: &Path) -> Self {
        Self::for_db_bytes(db_footprint_bytes(path))
    }
}

fn db_footprint_bytes(path: &Path) -> u64 {
    let main_bytes = std::fs::metadata(path).map_or(0, |m| m.len());
    let wal_bytes = std::fs::metadata(sidecar_path(path, "-wal")).map_or(0, |m| m.len());
    main_bytes.saturating_add(wal_bytes)
}

/// Applies connection pragmas safely under concurrent first-run opens.
///
/// Sets `busy_timeout` first, then retries `PRAGMA journal_mode = WAL` on
/// transient `SQLITE_BUSY` / `SQLITE_LOCKED` errors (SQLite can return
/// `SQLITE_BUSY` immediately without invoking the busy handler when multiple
/// connections simultaneously attempt a `DELETE -> WAL` journal transition on
/// a brand-new database file).
fn apply_connection_pragmas(conn: &Connection, profile: SqliteMemoryProfile) -> StoreResult<()> {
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

    let post_wal = format!(
        "PRAGMA foreign_keys = ON;\n\
         PRAGMA synchronous = NORMAL;\n\
         PRAGMA cache_size = {};\n\
         PRAGMA temp_store = MEMORY;\n\
         PRAGMA mmap_size = {};\n\
         PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT_BYTES};",
        profile.writer_cache_size_kib, profile.writer_mmap_size_bytes,
    );
    conn.execute_batch(&post_wal)?;
    Ok(())
}

/// Applies read-only pragmas to a lazily opened WAL read-pool connection.
///
/// `busy_timeout` is set first so concurrent opens/checkpoints wait cleanly;
/// `query_only = ON` enforces read-only semantics at the SQLite layer in
/// addition to `SQLITE_OPEN_READ_ONLY`.
fn apply_read_only_pragmas(conn: &Connection, profile: SqliteMemoryProfile) -> StoreResult<()> {
    let pragmas = format!(
        "PRAGMA busy_timeout = 5000;\n\
         PRAGMA query_only = ON;\n\
         PRAGMA foreign_keys = ON;\n\
         PRAGMA cache_size = {};\n\
         PRAGMA temp_store = MEMORY;\n\
         PRAGMA mmap_size = {};",
        profile.reader_cache_size_kib, profile.reader_mmap_size_bytes,
    );
    conn.execute_batch(&pragmas)?;
    Ok(())
}

/// RAII guard holding an initialized read-only SQLite connection from [`ReadPool`].
struct ReadConnGuard<'a> {
    guard: MutexGuard<'a, Option<Connection>>,
}

impl std::ops::Deref for ReadConnGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_ref()
            .expect("ReadConnGuard always holds an initialized SQLite connection")
    }
}

/// Lazily scaled fixed-capacity pool of read-only SQLite connections for
/// concurrent WAL reads.
///
/// Slots start empty (`None`) so opening an empty or idle database incurs zero
/// extra SQLite connections, schema caches, or mmap regions. Checkout prefers
/// the lowest-index already-open uncontended slot (so sequential reads reuse a
/// single connection), lazily materializes additional slots only under true
/// read concurrency, and falls back to a blocking lock when all slots are busy.
struct ReadPool {
    path: PathBuf,
    slots: Vec<Mutex<Option<Connection>>>,
    open_count: AtomicUsize,
    next: AtomicUsize,
}

impl ReadPool {
    fn lazy(path: PathBuf, max_size: usize) -> Self {
        let count = max_size.max(1);
        let mut slots = Vec::with_capacity(count);
        for _ in 0..count {
            slots.push(Mutex::new(None));
        }
        Self {
            path,
            slots,
            open_count: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
        }
    }

    fn capacity(&self) -> usize {
        self.slots.len()
    }

    fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Relaxed)
    }

    fn open_reader_conn(&self) -> StoreResult<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.path, flags)?;
        let profile = SqliteMemoryProfile::for_path(&self.path);
        apply_read_only_pragmas(&conn, profile)?;
        Ok(conn)
    }

    fn ensure_open<'a>(
        &self,
        mut guard: MutexGuard<'a, Option<Connection>>,
    ) -> StoreResult<ReadConnGuard<'a>> {
        if guard.is_none() {
            let conn = self.open_reader_conn()?;
            *guard = Some(conn);
            self.open_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(ReadConnGuard { guard })
    }

    fn checkout(&self) -> StoreResult<ReadConnGuard<'_>> {
        // 1. Prefer reusing an already-open, uncontended slot from lowest index
        // so sequential reads stay on a single warm SQLite connection.
        for slot in &self.slots {
            match slot.try_lock() {
                Ok(guard) if guard.is_some() => return Ok(ReadConnGuard { guard }),
                Ok(_) | Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(StoreError::LockPoisoned),
            }
        }

        // 2. No already-open slot was free; lazily open an unused slot on demand.
        for slot in &self.slots {
            match slot.try_lock() {
                Ok(guard) => return self.ensure_open(guard),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(StoreError::LockPoisoned),
            }
        }

        // 3. All slots are busy under heavy concurrency: wait round-robin.
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let guard = self.slots[idx]
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        self.ensure_open(guard)
    }

    /// Drops any uncontended idle reader connections so SQLite frees their
    /// schema caches, lookaside buffers, and page caches.
    fn release_idle_connections(&self) -> usize {
        let mut closed = 0usize;
        for slot in &self.slots {
            if let Ok(mut guard) = slot.try_lock()
                && guard.take().is_some()
            {
                self.open_count.fetch_sub(1, Ordering::Relaxed);
                closed += 1;
            }
        }
        closed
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
/// `Mutex<Connection>`, while file-backed databases also maintain a lazily
/// scaled pool of read-only WAL connections so concurrent reads (search, tree
/// loads, sidebar listings, knowledge queries, cost summaries) never block
/// behind active writes or stall streaming checkpoints, without opening unused
/// connections on an idle or empty workspace. In-memory (`:memory:`) stores
/// fall back cleanly to the primary connection for all queries.
/// Every method is synchronous and must not be called from a UI thread.
pub struct Store {
    conn: Mutex<Connection>,
    read_pool: Option<ReadPool>,
    memory_profile: SqliteMemoryProfile,
    secrets: Arc<dyn SecretStore>,
    path: Option<PathBuf>,
    load_tree_calls: AtomicU64,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("read_pool_size", &self.read_pool_size())
            .field("open_read_connections", &self.open_read_connections())
            .field("memory_profile", &self.memory_profile)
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
        let memory_profile = match &path {
            Some(db_path) => SqliteMemoryProfile::for_path(db_path),
            None => SqliteMemoryProfile::in_memory(),
        };
        apply_connection_pragmas(&conn, memory_profile)?;
        migrations::run(&mut conn)?;
        let read_pool = path
            .as_ref()
            .map(|db_path| ReadPool::lazy(db_path.clone(), READ_POOL_SIZE));
        let store = Self {
            conn: Mutex::new(conn),
            read_pool,
            memory_profile,
            secrets,
            path,
            load_tree_calls: AtomicU64::new(0),
        };
        store.seed_defaults()?;
        // Release temporary migration/seeding B-tree pages from the writer heap.
        let _ = store.with_conn(|conn| {
            conn.execute_batch("PRAGMA shrink_memory;")?;
            Ok(())
        });
        Ok(store)
    }

    /// Filesystem path of the database, or `None` for in-memory stores.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Configured maximum number of read-only WAL connections in the lazy read
    /// pool (`0` for in-memory stores, which fall back to the primary connection).
    #[must_use]
    pub fn read_pool_size(&self) -> usize {
        self.read_pool.as_ref().map_or(0, ReadPool::capacity)
    }

    /// Number of read-only WAL connections currently open in the lazy read pool.
    #[must_use]
    pub fn open_read_connections(&self) -> usize {
        self.read_pool.as_ref().map_or(0, ReadPool::open_count)
    }

    /// Adaptive SQLite memory pragma profile selected when this store was opened.
    #[must_use]
    pub fn memory_profile(&self) -> SqliteMemoryProfile {
        self.memory_profile
    }

    /// Releases unused SQLite heap pages (`PRAGMA shrink_memory`) on the primary
    /// connection and closes any uncontended idle connections in the lazy read
    /// pool, returning the number of reader connections closed.
    ///
    /// Uses non-blocking `try_lock` so active queries are never stalled; closed
    /// readers reopen transparently on the next read.
    pub fn release_idle_memory(&self) -> usize {
        if let Ok(conn) = self.conn.try_lock() {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
        self.read_pool
            .as_ref()
            .map_or(0, ReadPool::release_idle_connections)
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
    /// user later deletes are never resurrected. Each flag is checked on the
    /// primary connection (avoiding eager reader-pool warm-up during `Store::open`)
    /// and re-checked inside a `BEGIN IMMEDIATE` transaction so concurrent
    /// first-run opens never race.
    fn seed_defaults(&self) -> StoreResult<()> {
        let has_presets =
            self.with_conn(|conn| crate::repo::get_setting_tx(conn, SEED_PRESETS_FLAG))?;
        if has_presets.is_none() {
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
        let has_providers =
            self.with_conn(|conn| crate::repo::get_setting_tx(conn, SEED_PROVIDERS_FLAG))?;
        if has_providers.is_none() {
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
        let has_templates =
            self.with_conn(|conn| crate::repo::get_setting_tx(conn, SEED_PROMPT_TEMPLATES_FLAG))?;
        if has_templates.is_none() {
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
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use shale_core::{Conversation, Message, MessageStatus, ProviderKind, TokenUsage};
    use tempfile::tempdir;

    use super::Store;
    use crate::MemorySecretStore;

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

    #[test]
    fn empty_db_uses_bounded_pragmas_and_lazy_read_pool_scales_and_trims() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("lazy_empty_budget.db");

        let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());

        // Configured capacity stays 4, but Store::open opens 0 read-only connections on an empty DB.
        assert_eq!(store.read_pool_size(), super::READ_POOL_SIZE);
        assert_eq!(store.open_read_connections(), 0);

        // Empty DB selects the compact cache/mmap profile (2 MiB cache cap, mmap disabled).
        let profile = store.memory_profile();
        assert_eq!(profile, super::SqliteMemoryProfile::for_db_bytes(0));
        assert_eq!(profile.writer_cache_size_kib, -2_000);
        assert_eq!(profile.writer_mmap_size_bytes, 0);
        assert_eq!(profile.reader_cache_size_kib, -2_000);
        assert_eq!(profile.reader_mmap_size_bytes, 0);

        // Verify SQLite pragmas applied on the writer connection match the bounded empty profile.
        let (writer_cache, writer_mmap): (i64, i64) = store
            .with_conn(|conn| {
                let cache: i64 = conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let mmap: i64 = conn.query_row("PRAGMA mmap_size;", [], |r| r.get(0))?;
                Ok((cache, mmap))
            })
            .unwrap();
        assert_eq!(writer_cache, -2_000);
        assert_eq!(writer_mmap, 0);

        // Sequential reads materialize and reuse only a single read-pool connection.
        for _ in 0..8 {
            assert!(store.list_conversations().unwrap().is_empty());
            assert!(!store.list_presets().unwrap().is_empty());
            assert!(!store.list_provider_configs().unwrap().is_empty());
        }
        assert_eq!(
            store.open_read_connections(),
            1,
            "sequential reads must reuse slot 0 rather than warming all 4 reader connections"
        );

        // Verify reader pragma matches the compact empty-DB profile.
        let (reader_cache, reader_mmap): (i64, i64) = store
            .with_read_conn(|conn| {
                let cache: i64 = conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let mmap: i64 = conn.query_row("PRAGMA mmap_size;", [], |r| r.get(0))?;
                Ok((cache, mmap))
            })
            .unwrap();
        assert_eq!(reader_cache, -2_000);
        assert_eq!(reader_mmap, 0);

        // Concurrent overlapping reads lazily scale up a second reader connection on demand.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let hold_store = Arc::clone(&store);
        let holder = thread::spawn(move || {
            hold_store
                .with_read_conn(|conn| {
                    let _: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
                    entered_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("second reader should complete while slot 0 is held");
                    Ok(())
                })
                .unwrap();
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first reader acquired slot 0");

        assert!(store.list_conversations().unwrap().is_empty());
        assert_eq!(
            store.open_read_connections(),
            2,
            "overlapping concurrent read should lazily open slot 1"
        );
        release_tx.send(()).unwrap();
        holder.join().expect("holder thread panicked");

        // Releasing idle memory drops all uncontended reader connections and shrinks writer heap.
        let closed = store.release_idle_memory();
        assert_eq!(closed, 2);
        assert_eq!(store.open_read_connections(), 0);

        // Subsequent reads reopen lazily and succeed.
        assert!(!store.list_presets().unwrap().is_empty());
        assert_eq!(store.open_read_connections(), 1);

        // Medium and large DB profiles preserve scaled cache & mmap budgets.
        let med = super::SqliteMemoryProfile::for_db_bytes(8 * 1024 * 1024);
        assert_eq!(med.reader_cache_size_kib, -8_000);
        assert_eq!(med.reader_mmap_size_bytes, 33_554_432);

        let large = super::SqliteMemoryProfile::for_db_bytes(64 * 1024 * 1024);
        assert_eq!(large.writer_cache_size_kib, -16_000);
        assert_eq!(large.reader_cache_size_kib, -16_000);
        assert_eq!(large.reader_mmap_size_bytes, 268_435_456);
    }
}
