//! Connection management: opening, pragmas, migrations, and first-run seeding.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;
use shale_core::SecretStore;

use crate::error::{StoreError, StoreResult};
use crate::migrations;

/// Pragmas applied to every connection on open.
const CONNECTION_PRAGMAS: &str = "PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;
PRAGMA cache_size = -64000;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 268435456;";

/// Setting flag recording that built-in presets were seeded once.
const SEED_PRESETS_FLAG: &str = "seed.builtin_presets.v1";
/// Setting flag recording that default provider configs were seeded once.
const SEED_PROVIDERS_FLAG: &str = "seed.default_providers.v1";

/// Handle to the local Shale database.
///
/// `Store` is `Send + Sync`: the single SQLite connection is guarded by a
/// mutex, so it can be shared behind an `Arc` across background workers.
/// Every method is synchronous and must not be called from a UI thread.
pub struct Store {
    conn: Mutex<Connection>,
    secrets: Arc<dyn SecretStore>,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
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
    pub fn open(path: impl AsRef<Path>, secrets: Arc<dyn SecretStore>) -> StoreResult<Self> {
        let path = path.as_ref();
        if path.as_os_str() == ":memory:" {
            return Self::open_in_memory(secrets);
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn, secrets, Some(path.to_path_buf()))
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
        conn.execute_batch(CONNECTION_PRAGMAS)?;
        migrations::run(&mut conn)?;
        let store = Self {
            conn: Mutex::new(conn),
            secrets,
            path,
        };
        store.seed_defaults()?;
        Ok(store)
    }

    /// Filesystem path of the database, or `None` for in-memory stores.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The secret store used for API keys and MCP secret values.
    #[must_use]
    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.secrets
    }

    /// Current schema version.
    pub fn schema_version(&self) -> StoreResult<i64> {
        self.with_conn(|conn| migrations::current_version(conn))
    }

    fn lock(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::LockPoisoned)
    }

    /// Runs `f` with exclusive access to the connection.
    pub(crate) fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut guard = self.lock()?;
        f(&mut guard)
    }

    /// Runs `f` inside a transaction that commits on `Ok` and rolls back on `Err`.
    pub(crate) fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Seeds built-in presets and default provider configs exactly once.
    ///
    /// A flag in `app_settings` records completion so presets or providers the
    /// user later deletes are never resurrected.
    fn seed_defaults(&self) -> StoreResult<()> {
        if self.get_setting(SEED_PRESETS_FLAG)?.is_none() {
            self.with_tx(|tx| {
                for (idx, preset) in shale_core::builtin_presets().iter().enumerate() {
                    crate::repo::upsert_preset_tx(tx, preset, idx as i64)?;
                }
                crate::repo::set_setting_tx(tx, SEED_PRESETS_FLAG, "1")
            })?;
        }
        if self.get_setting(SEED_PROVIDERS_FLAG)?.is_none() {
            self.with_tx(|tx| {
                for (idx, cfg) in shale_core::ProviderConfig::default_configs()
                    .iter()
                    .enumerate()
                {
                    crate::repo::upsert_provider_config_tx(tx, cfg, idx as i64)?;
                }
                crate::repo::set_setting_tx(tx, SEED_PROVIDERS_FLAG, "1")
            })?;
        }
        Ok(())
    }
}
