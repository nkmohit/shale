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
    /// - Refuses symlink and non-regular destinations (both before writing and
    ///   immediately prior to the final atomic rename).
    /// - Writes first into a private sibling staging directory (`0o700` on Unix)
    ///   so no partial or world-readable file is ever visible at `dest`.
    /// - Sets owner-only `0o600` permissions on Unix and `sync_all()`s the file
    ///   before verification.
    /// - Runs [`verify_backup_file`] (SQLite header check, `PRAGMA quick_check(1)`,
    ///   and Shale schema verification) before atomically renaming into `dest`.
    pub fn backup_to_path(&self, dest: &Path) -> StoreResult<BackupReport> {
        let parent = validate_backup_or_target_path(dest, "backup destination")?;
        if let Some(live_path) = self.path()
            && same_existing_file(live_path, dest)
        {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "refusing to back up database onto its active path: {}",
                    dest.display()
                ),
            )));
        }

        reject_symlink_or_non_file(dest)?;
        ensure_backup_parent_dir(parent)?;

        // Stage inside a private 0o700 sibling directory so SQLite's VACUUM INTO
        // never exposes a world-readable temporary file on multi-user systems,
        // while staying on the same filesystem for atomic rename into `dest`.
        let staging_dir = parent.join(format!(".shale-backup-{}.d", uuid::Uuid::now_v7()));
        create_private_temp_dir(&staging_dir)?;

        struct StagingDirGuard {
            dir: PathBuf,
        }
        impl Drop for StagingDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let _staging_guard = StagingDirGuard {
            dir: staging_dir.clone(),
        };

        let tmp_db_path = staging_dir.join("backup.db");
        let tmp_db_str = tmp_db_path.to_str().ok_or_else(|| {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "backup staging path is not valid UTF-8: {}",
                    tmp_db_path.display()
                ),
            ))
        })?;

        self.with_conn(|conn| {
            conn.execute("VACUUM INTO ?1", rusqlite::params![tmp_db_str])?;
            Ok(())
        })?;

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

        // Re-check destination immediately before atomic rename to reject symlink races.
        reject_symlink_or_non_file(dest)?;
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
}

/// Summary returned by [`Store::backup_to_path`] and [`verify_backup_file`].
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

fn ensure_backup_parent_dir(parent: &Path) -> StoreResult<()> {
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if !parent.is_dir() && !meta.is_dir() {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "backup parent path is not a directory: {}",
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

fn same_existing_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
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

/// Verifies that `path` is a regular, non-symlink, structurally intact Shale
/// SQLite 3 backup file.
///
/// Validation checks:
/// 1. `path` exists, is a regular file, and is not a symlink (`O_NOFOLLOW` on Unix).
/// 2. The 16-byte SQLite 3 magic header (`SQLite format 3\0`) is present.
/// 3. `PRAGMA quick_check(1)` passes on a read-only SQLite connection.
/// 4. The database contains Shale's `schema_migrations` table at a supported
///    schema version (and core `conversations`/`messages` tables).
pub fn verify_backup_file(path: &Path) -> StoreResult<BackupReport> {
    if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid backup file path: {}", path.display()),
        )));
    }

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to verify symlink backup path: {}", path.display()),
        )));
    }
    if !meta.file_type().is_file() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to verify non-regular backup file: {}",
                path.display()
            ),
        )));
    }

    let bytes = meta.len();
    if bytes < SQLITE_HEADER_MAGIC.len() as u64 {
        return Err(StoreError::corrupt(
            "backup_header",
            format!("backup file is too small to be a valid SQLite 3 database ({bytes} bytes)"),
        ));
    }

    {
        let mut file = open_regular_readonly_nofollow(path)?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header)?;
        if &header != SQLITE_HEADER_MAGIC {
            return Err(StoreError::corrupt(
                "backup_header",
                "file does not start with a valid SQLite 3 header",
            ));
        }
    }

    crate::secrets::quick_check_readonly_path(path, None)?;

    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;

    let schema_version = migrations::current_version(&conn)?;
    let latest = migrations::latest_version();
    if schema_version <= 0 {
        return Err(StoreError::corrupt(
            "backup_schema",
            "backup file is not a valid Shale database (missing schema_migrations)",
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
                format!("backup database is missing required Shale table `{required_table}`"),
            ));
        }
    }

    Ok(BackupReport {
        destination: path.to_path_buf(),
        bytes,
        schema_version,
    })
}

fn next_pre_restore_backup_path(target_db_path: &Path) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut candidate = sidecar_path(target_db_path, &format!(".pre-restore.{stamp}"));
    let mut counter: u32 = 1;
    while std::fs::symlink_metadata(&candidate).is_ok() {
        candidate = sidecar_path(target_db_path, &format!(".pre-restore.{stamp}.{counter}"));
        counter = counter.saturating_add(1);
    }
    candidate
}

/// Safely verifies `backup_path` and restores it into `target_db_path`.
///
/// Callers must ensure no live [`Store`] or other process holds open handles to
/// `target_db_path` while restoring.
///
/// Guarantees:
/// - Refuses symlinks and non-regular files for both `backup_path`,
///   `target_db_path`, and any `-wal`/`-shm`/`-journal` sidecars.
/// - Runs [`verify_backup_file`] (including `PRAGMA quick_check(1)` and Shale
///   schema validation) before touching `target_db_path`, and again on the
///   private staged copy inside `target_db_path`'s parent directory to prevent
///   TOCTOU swaps and cross-filesystem partial writes.
/// - Moves any existing `target_db_path` (and its sidecars) to a timestamped
///   `.pre-restore.<UTC>` sibling safety backup before atomic rename, and cleans
///   any stale `-wal`/`-shm`/`-journal` sidecars so old WAL frames cannot replay
///   onto the restored database.
pub fn restore_database_from_backup(
    backup_path: &Path,
    target_db_path: &Path,
) -> StoreResult<RestoreReport> {
    let target_parent = validate_backup_or_target_path(target_db_path, "restore target database")?;
    let _initial_verified = verify_backup_file(backup_path)?;

    if same_existing_file(backup_path, target_db_path) {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "backup path and target database path refer to the same file: {}",
                target_db_path.display()
            ),
        )));
    }

    ensure_private_dir(target_parent)?;
    reject_symlink_or_non_file(target_db_path)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        reject_symlink_or_non_file(&sidecar_path(target_db_path, suffix))?;
    }

    struct TempFileGuard {
        path: PathBuf,
        armed: bool,
    }
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.path);
                for suffix in SQLITE_SIDECAR_SUFFIXES {
                    let _ = std::fs::remove_file(sidecar_path(&self.path, suffix));
                }
            }
        }
    }

    let staged_path = target_parent.join(format!(".shale-restore-{}.tmp", uuid::Uuid::now_v7()));
    let mut staged_guard = TempFileGuard {
        path: staged_path.clone(),
        armed: true,
    };

    // Copy the verified backup into a private 0o600 sibling temp file so the
    // final rename is atomic on the target filesystem and leaves `backup_path` intact.
    {
        let mut src = open_regular_readonly_nofollow(backup_path)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(o_nofollow_flag());
        }
        let mut dst = opts.open(&staged_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            dst.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
    }

    // Re-verify the exact staged bytes that will replace `target_db_path`.
    let _staged_verified = verify_backup_file(&staged_path)?;

    // Safely move any existing target database (plus its sidecars) aside before
    // installing the restored database, or clean any orphaned stale sidecars.
    let mut moved_sidecars: Vec<(PathBuf, PathBuf)> = Vec::new();
    let previous_db_backup = match std::fs::symlink_metadata(target_db_path) {
        Ok(meta) if meta.file_type().is_file() => {
            let safety_backup = next_pre_restore_backup_path(target_db_path);
            std::fs::rename(target_db_path, &safety_backup)?;
            for suffix in SQLITE_SIDECAR_SUFFIXES {
                let src = sidecar_path(target_db_path, suffix);
                match std::fs::symlink_metadata(&src) {
                    Ok(sidecar_meta) if sidecar_meta.file_type().is_file() => {
                        let dst = sidecar_path(&safety_backup, suffix);
                        if std::fs::rename(&src, &dst).is_ok() {
                            moved_sidecars.push((src, dst));
                        } else {
                            let _ = std::fs::remove_file(&src);
                        }
                    }
                    Ok(_) => {
                        return Err(StoreError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("refusing to touch non-regular sidecar: {}", src.display()),
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(StoreError::Io(e)),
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
                if let Ok(sidecar_meta) = std::fs::symlink_metadata(&stale)
                    && sidecar_meta.file_type().is_file()
                {
                    let _ = std::fs::remove_file(&stale);
                }
            }
            None
        }
        Err(e) => return Err(StoreError::Io(e)),
    };

    // Atomically install the verified staged copy as `target_db_path`.
    if let Err(rename_err) = std::fs::rename(&staged_path, target_db_path) {
        if let Some(prev) = &previous_db_backup {
            let _ = std::fs::rename(prev, target_db_path);
            for (orig_sidecar, moved_sidecar) in moved_sidecars {
                let _ = std::fs::rename(moved_sidecar, orig_sidecar);
            }
        }
        return Err(StoreError::Io(rename_err));
    }
    staged_guard.armed = false;

    // Remove any lingering sidecars on the restored path just in case.
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let stale = sidecar_path(target_db_path, suffix);
        if let Ok(sidecar_meta) = std::fs::symlink_metadata(&stale)
            && sidecar_meta.file_type().is_file()
        {
            let _ = std::fs::remove_file(&stale);
        }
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
}
