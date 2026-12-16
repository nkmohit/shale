//! [`SecretStore`] implementations: an in-memory store for tests and headless
//! environments, and an OS keychain store behind the `system-keyring` feature.
//!
//! On Linux, `KeyringSecretStore` uses the D-Bus Secret Service (GNOME Keyring
//! or KWallet) through `keyring`'s `async-secret-service` feature. A Secret
//! Service daemon must be running on the session bus. When the startup probe
//! cannot reach one, callers fall back to [`MemorySecretStore`]. That store is
//! volatile: entries are discarded when the process exits and are never written
//! to disk.
//!
//! These stores are synchronous and may block on OS IPC (Secret Service, Keychain
//! Services, Credential Manager). Call them from blocking worker threads, never
//! from a UI thread or async executor thread.
//!
//! Secret values are only ever handled as [`SecretKey`], which redacts itself in
//! `Debug`/`Display` and zeroes its buffer on drop. Error messages produced here
//! never include secret values.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use shale_core::{CoreError, CoreResult, SecretKey, SecretStore};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

/// Service name under which all Shale secrets are registered with the OS keychain.
pub const KEYCHAIN_SERVICE: &str = "shale";

/// Default upper bound for the background OS keychain availability probe before
/// falling back to volatile in-memory storage.
pub const DEFAULT_KEYCHAIN_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

fn unavailable(msg: impl Into<String>) -> CoreError {
    CoreError::SecretStoreUnavailable(msg.into())
}

/// Thread-safe in-memory [`SecretStore`]. Contents vanish when dropped.
#[derive(Default)]
pub struct MemorySecretStore {
    inner: RwLock<HashMap<String, SecretKey>>,
}

impl MemorySecretStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of stored secrets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.read().map_or(0, |m| m.len())
    }

    /// Returns `true` if no secrets are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Lists stored account names (never values), sorted.
    #[must_use]
    pub fn accounts(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .inner
            .read()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }
}

impl std::fmt::Debug for MemorySecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySecretStore")
            .field("accounts", &self.len())
            .finish()
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let map = self
            .inner
            .read()
            .map_err(|_| unavailable("memory secret store lock poisoned"))?;
        Ok(map.get(account).cloned())
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        let mut map = self
            .inner
            .write()
            .map_err(|_| unavailable("memory secret store lock poisoned"))?;
        map.insert(account.to_owned(), secret.clone());
        Ok(())
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        let mut map = self
            .inner
            .write()
            .map_err(|_| unavailable("memory secret store lock poisoned"))?;
        map.remove(account);
        Ok(())
    }
}

/// OS keychain-backed [`SecretStore`] (macOS Keychain, Windows Credential
/// Manager, Linux D-Bus Secret Service).
#[cfg(feature = "system-keyring")]
#[derive(Debug, Clone)]
pub struct KeyringSecretStore {
    service: String,
}

#[cfg(feature = "system-keyring")]
impl Default for KeyringSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "system-keyring")]
impl KeyringSecretStore {
    /// Creates a store using the standard `"shale"` service name.
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(KEYCHAIN_SERVICE)
    }

    /// Creates a store under a custom service name (used by tests to avoid
    /// touching real entries).
    #[must_use]
    pub fn with_service(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, account: &str) -> CoreResult<keyring::Entry> {
        keyring::Entry::new(&self.service, account)
            .map_err(|e| unavailable(format!("keychain entry error: {e}")))
    }
}

/// Maps a keyring failure to the [`SecretStore`] contract: `NoEntry` is a
/// normal "absent" outcome, everything else is an availability error.
#[cfg(feature = "system-keyring")]
fn map_keyring_error<T>(res: Result<T, keyring::Error>) -> CoreResult<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(unavailable(format!("keychain error: {e}"))),
    }
}

#[cfg(feature = "system-keyring")]
impl SecretStore for KeyringSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let entry = self.entry(account)?;
        Ok(map_keyring_error(entry.get_password())?.map(SecretKey::new))
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        let entry = self.entry(account)?;
        entry
            .set_password(secret.expose())
            .map_err(|e| unavailable(format!("keychain error: {e}")))
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        let entry = self.entry(account)?;
        map_keyring_error(entry.delete_credential()).map(|_| ())
    }
}

/// Returns the platform's secure secret store.
///
/// With the `system-keyring` feature this probes the OS keychain and returns a
/// [`KeyringSecretStore`] if it is reachable. If the keychain is unavailable
/// (for example a headless host with no keychain backend) or the feature is
/// disabled, this returns an error instead of silently degrading: callers
/// decide whether to fall back to a [`MemorySecretStore`], which means keys are
/// not persisted across restarts.
pub fn default_secret_store() -> StoreResult<Arc<dyn SecretStore>> {
    #[cfg(feature = "system-keyring")]
    {
        let store = KeyringSecretStore::new();
        store
            .get("shale:availability-probe")
            .map_err(|e| StoreError::SecretStore(e.to_string()))?;
        Ok(Arc::new(store))
    }
    #[cfg(not(feature = "system-keyring"))]
    {
        Err(StoreError::SecretStore(
            "built without the `system-keyring` feature".to_owned(),
        ))
    }
}

/// Active storage backend behind a resolved [`SecretStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretBackendStatus {
    /// OS-managed persistent keychain (macOS Keychain, Windows Credential
    /// Manager, or Linux D-Bus Secret Service).
    Keychain,
    /// Volatile process-local in-memory fallback whose entries vanish on exit.
    VolatileMemory {
        /// Human-readable reason the OS keychain could not be used.
        reason: String,
    },
}

impl SecretBackendStatus {
    /// Returns `true` when credentials are persisted by the OS keychain.
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        matches!(self, Self::Keychain)
    }

    /// Returns `true` when credentials live only in volatile process memory.
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        !self.is_persistent()
    }

    /// Short human-readable backend label suitable for UI display and logs.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Keychain => "OS Keychain",
            Self::VolatileMemory { .. } => "Volatile Memory (session-only)",
        }
    }

    /// Underlying reason for falling back to volatile memory, if applicable.
    #[must_use]
    pub fn fallback_reason(&self) -> Option<&str> {
        match self {
            Self::Keychain => None,
            Self::VolatileMemory { reason } => Some(reason.as_str()),
        }
    }

    /// Actionable user-facing warning message when credentials are volatile.
    #[must_use]
    pub fn warning_message(&self) -> Option<String> {
        match self {
            Self::Keychain => None,
            Self::VolatileMemory { reason } => Some(format!(
                "OS keychain is unavailable ({reason}). API keys saved in Shale will stay in volatile memory for this session only and will be lost on restart. Set provider environment variables (e.g. OPENAI_API_KEY, ANTHROPIC_API_KEY) for persistent headless configuration."
            )),
        }
    }
}

/// A resolved [`SecretStore`] paired with its explicit [`SecretBackendStatus`].
#[derive(Clone)]
pub struct ResolvedSecretStore {
    store: Arc<dyn SecretStore>,
    status: SecretBackendStatus,
}

impl ResolvedSecretStore {
    /// Pairs a [`SecretStore`] implementation with its backend status.
    #[must_use]
    pub fn new(store: Arc<dyn SecretStore>, status: SecretBackendStatus) -> Self {
        Self { store, status }
    }

    /// Returns a reference to the underlying [`SecretStore`].
    #[must_use]
    pub fn store(&self) -> &Arc<dyn SecretStore> {
        &self.store
    }

    /// Consumes `self`, returning the underlying [`SecretStore`].
    #[must_use]
    pub fn into_store(self) -> Arc<dyn SecretStore> {
        self.store
    }

    /// Returns the resolved [`SecretBackendStatus`].
    #[must_use]
    pub fn status(&self) -> &SecretBackendStatus {
        &self.status
    }

    /// Returns `true` when backed by a persistent OS keychain.
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        self.status.is_persistent()
    }

    /// Returns `true` when backed by volatile in-memory storage.
    #[must_use]
    pub fn is_volatile(&self) -> bool {
        self.status.is_volatile()
    }
}

impl std::fmt::Debug for ResolvedSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedSecretStore")
            .field("status", &self.status)
            .finish()
    }
}

enum ProbeState {
    Pending {
        started_at: Instant,
    },
    Resolved {
        backend: Arc<dyn SecretStore>,
        status: SecretBackendStatus,
    },
}

struct ProbeInner {
    state: Mutex<ProbeState>,
    ready: Condvar,
    fallback: Arc<MemorySecretStore>,
    timeout: Duration,
}

/// Non-blocking [`SecretStore`] handle that probes the OS keychain on a
/// background thread with a bounded timeout, falling back transparently to
/// [`MemorySecretStore`] without ever stalling UI startup.
pub struct DeferredSecretStore {
    inner: Arc<ProbeInner>,
}

impl DeferredSecretStore {
    /// Spawns a background OS keychain availability probe using
    /// [`DEFAULT_KEYCHAIN_PROBE_TIMEOUT`] and returns immediately.
    #[must_use]
    pub fn spawn_probe() -> Arc<Self> {
        Self::spawn_probe_with_timeout(DEFAULT_KEYCHAIN_PROBE_TIMEOUT)
    }

    /// Spawns a background OS keychain availability probe bounded by `timeout`
    /// and returns immediately.
    #[must_use]
    pub fn spawn_probe_with_timeout(timeout: Duration) -> Arc<Self> {
        Self::from_probe_fn(timeout, default_secret_store)
    }

    /// Spawns a background probe running `probe_fn`, bounded by `timeout`, and
    /// returns immediately without blocking the caller.
    #[must_use]
    pub fn from_probe_fn<F>(timeout: Duration, probe_fn: F) -> Arc<Self>
    where
        F: FnOnce() -> StoreResult<Arc<dyn SecretStore>> + Send + 'static,
    {
        let fallback = Arc::new(MemorySecretStore::new());
        let inner = Arc::new(ProbeInner {
            state: Mutex::new(ProbeState::Pending {
                started_at: Instant::now(),
            }),
            ready: Condvar::new(),
            fallback,
            timeout,
        });

        let bg = Arc::clone(&inner);
        let spawned = thread::Builder::new()
            .name("shale-keychain-probe".to_owned())
            .spawn(move || {
                let outcome = probe_fn();
                let mut guard = bg.state.lock().unwrap_or_else(|e| e.into_inner());
                // Only settle if a caller has not already timed out and locked in
                // the volatile fallback, preventing silent split-brain writes.
                if matches!(*guard, ProbeState::Pending { .. }) {
                    *guard = match outcome {
                        Ok(store) => ProbeState::Resolved {
                            backend: store,
                            status: SecretBackendStatus::Keychain,
                        },
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "OS keychain unavailable; falling back to volatile in-memory secret store"
                            );
                            ProbeState::Resolved {
                                backend: Arc::clone(&bg.fallback) as Arc<dyn SecretStore>,
                                status: SecretBackendStatus::VolatileMemory {
                                    reason: err.to_string(),
                                },
                            }
                        }
                    };
                    bg.ready.notify_all();
                }
            });

        if let Err(err) = spawned {
            let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = ProbeState::Resolved {
                backend: Arc::clone(&inner.fallback) as Arc<dyn SecretStore>,
                status: SecretBackendStatus::VolatileMemory {
                    reason: format!("failed to spawn keychain probe thread: {err}"),
                },
            };
            inner.ready.notify_all();
        }

        Arc::new(Self { inner })
    }

    /// Constructs an already-settled volatile [`DeferredSecretStore`].
    #[must_use]
    pub fn volatile(reason: impl Into<String>) -> Arc<Self> {
        let fallback = Arc::new(MemorySecretStore::new());
        let inner = Arc::new(ProbeInner {
            state: Mutex::new(ProbeState::Resolved {
                backend: Arc::clone(&fallback) as Arc<dyn SecretStore>,
                status: SecretBackendStatus::VolatileMemory {
                    reason: reason.into(),
                },
            }),
            ready: Condvar::new(),
            fallback,
            timeout: Duration::ZERO,
        });
        Arc::new(Self { inner })
    }

    /// Non-blocking status check: returns `Some(status)` once the probe has
    /// completed or exceeded its timeout, or `None` while still probing.
    #[must_use]
    pub fn try_status(&self) -> Option<SecretBackendStatus> {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            ProbeState::Resolved { status, .. } => Some(status.clone()),
            ProbeState::Pending { started_at } if started_at.elapsed() >= self.inner.timeout => {
                let status = self.settle_timeout_locked(&mut guard);
                Some(status)
            }
            ProbeState::Pending { .. } => None,
        }
    }

    /// Returns `true` if the background probe has already settled.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.try_status().is_some()
    }

    /// Blocks the calling worker thread until the probe settles or its
    /// configured timeout elapses, returning the resolved [`SecretBackendStatus`].
    ///
    /// Call only from a background/blocking thread, never from the UI thread.
    #[must_use]
    pub fn wait_status(&self) -> SecretBackendStatus {
        let (_, status) = self.wait_resolved_pair();
        status
    }

    /// Waits up to `max_wait` for the probe to settle without prematurely
    /// forcing a fallback before the probe's own configured timeout expires.
    #[must_use]
    pub fn wait_status_timeout(&self, max_wait: Duration) -> Option<SecretBackendStatus> {
        let wait_deadline = Instant::now() + max_wait;
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                ProbeState::Resolved { status, .. } => return Some(status.clone()),
                ProbeState::Pending { started_at } => {
                    let probe_deadline = *started_at + self.inner.timeout;
                    let now = Instant::now();
                    if now >= probe_deadline {
                        return Some(self.settle_timeout_locked(&mut guard));
                    }
                    if now >= wait_deadline {
                        return None;
                    }
                    let remaining = wait_deadline
                        .min(probe_deadline)
                        .saturating_duration_since(now);
                    let (next_guard, _) = self
                        .inner
                        .ready
                        .wait_timeout(guard, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            }
        }
    }

    fn wait_resolved_pair(&self) -> (Arc<dyn SecretStore>, SecretBackendStatus) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                ProbeState::Resolved { backend, status } => {
                    return (Arc::clone(backend), status.clone());
                }
                ProbeState::Pending { started_at } => {
                    let probe_deadline = *started_at + self.inner.timeout;
                    let now = Instant::now();
                    if now >= probe_deadline {
                        let status = self.settle_timeout_locked(&mut guard);
                        return (
                            Arc::clone(&self.inner.fallback) as Arc<dyn SecretStore>,
                            status,
                        );
                    }
                    let remaining = probe_deadline.saturating_duration_since(now);
                    let (next_guard, _) = self
                        .inner
                        .ready
                        .wait_timeout(guard, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            }
        }
    }

    fn settle_timeout_locked(&self, guard: &mut ProbeState) -> SecretBackendStatus {
        let reason = format!(
            "OS keychain probe timed out after {} ms",
            self.inner.timeout.as_millis()
        );
        tracing::warn!(reason = %reason, "falling back to volatile in-memory secret store");
        let status = SecretBackendStatus::VolatileMemory { reason };
        *guard = ProbeState::Resolved {
            backend: Arc::clone(&self.inner.fallback) as Arc<dyn SecretStore>,
            status: status.clone(),
        };
        self.inner.ready.notify_all();
        status
    }

    /// Resolves into a [`ResolvedSecretStore`] once the background probe completes
    /// or reaches its timeout.
    #[must_use]
    pub fn wait_resolved(&self) -> ResolvedSecretStore {
        let (store, status) = self.wait_resolved_pair();
        ResolvedSecretStore::new(store, status)
    }
}

impl std::fmt::Debug for DeferredSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = self.try_status();
        f.debug_struct("DeferredSecretStore")
            .field(
                "status",
                &status
                    .as_ref()
                    .map_or("Pending", SecretBackendStatus::label),
            )
            .finish()
    }
}

impl SecretStore for DeferredSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let (backend, _) = self.wait_resolved_pair();
        backend.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        let (backend, _) = self.wait_resolved_pair();
        backend.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        let (backend, _) = self.wait_resolved_pair();
        backend.delete(account)
    }
}

/// Probes OS keychain health on a background thread with a bounded `timeout`,
/// returning a [`ResolvedSecretStore`] with explicit [`SecretBackendStatus`].
#[must_use]
pub fn probe_secret_store_with_timeout(timeout: Duration) -> ResolvedSecretStore {
    let deferred = DeferredSecretStore::spawn_probe_with_timeout(timeout);
    deferred.wait_resolved()
}

/// Summary returned by [`checkpoint_store_wal`] after running
/// `PRAGMA wal_checkpoint(TRUNCATE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpointReport {
    /// Non-zero if another database reader prevented full checkpointing.
    pub busy: i64,
    /// Number of modified frames in the WAL log.
    pub log_frames: i64,
    /// Number of WAL frames written back into the main database file.
    pub checkpointed_frames: i64,
}

/// Flushes and truncates the SQLite WAL file (`PRAGMA wal_checkpoint(TRUNCATE)`)
/// so a clean application exit leaves no uncheckpointed WAL frames on disk.
///
/// For in-memory stores this is a no-op returning zeroed counts.
pub fn checkpoint_store_wal(store: &Store) -> StoreResult<WalCheckpointReport> {
    if store.path().is_none() {
        return Ok(WalCheckpointReport {
            busy: 0,
            log_frames: 0,
            checkpointed_frames: 0,
        });
    }
    store.with_conn(|conn| {
        let (busy, log_frames, checkpointed_frames) =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        Ok(WalCheckpointReport {
            busy,
            log_frames,
            checkpointed_frames,
        })
    })
}

/// Setting key storing the Unix timestamp (seconds) of the last successful
/// background `PRAGMA quick_check(1)` run.
pub const LAST_INTEGRITY_CHECK_SETTING_KEY: &str = "maintenance.last_quick_check_unix";

/// Default throttle interval between background `PRAGMA quick_check(1)` runs (7 days).
pub const DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;

/// Outcome of a throttled background SQLite integrity check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityCheckOutcome {
    /// Skipped because the store is in-memory or a recent check already succeeded
    /// within the throttle interval.
    Skipped,
    /// `PRAGMA quick_check(1)` reported `"ok"`.
    Healthy,
    /// `PRAGMA quick_check(1)` reported a non-fatal finding that was repaired in
    /// place via `REINDEX` / FTS5 `rebuild` and then passed `quick_check`.
    Repaired { initial_finding: String },
    /// `PRAGMA quick_check(1)` reported an issue that persisted even after
    /// non-destructive `REINDEX` / FTS5 `rebuild`. The database is left intact so
    /// the user can decide how to back up or recover their data.
    NeedsUserAttention { detail: String },
}

/// Executes a SQLite structural integrity check (`PRAGMA quick_check(1)`).
///
/// Note that `PRAGMA quick_check(1)` still scans every page of the database;
/// call this from a background worker rather than synchronously on startup.
pub fn quick_check_store(store: &Store) -> StoreResult<()> {
    store.with_read_conn(|conn| {
        let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if status.eq_ignore_ascii_case("ok") {
            Ok(())
        } else {
            Err(StoreError::corrupt("sqlite_quick_check", status))
        }
    })
}

/// Attempts non-destructive in-place repair of SQLite B-tree and FTS5 indexes.
///
/// Runs `REINDEX` and rebuilds known FTS5 virtual tables (`messages_fts`,
/// `knowledge_chunks_fts`) when present. Never deletes or quarantines user data.
pub fn repair_store_indexes(store: &Store) -> StoreResult<()> {
    store.with_conn(|conn| {
        conn.execute_batch("REINDEX;")?;

        for fts_table in ["messages_fts", "knowledge_chunks_fts"] {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [fts_table],
                |row| row.get(0),
            )?;
            if exists {
                let sql = format!("INSERT INTO {fts_table}({fts_table}) VALUES('rebuild');");
                conn.execute_batch(&sql)?;
            }
        }

        Ok(())
    })
}

/// Runs a throttled `PRAGMA quick_check(1)` off the startup path, attempting
/// non-destructive [`repair_store_indexes`] before reporting an unresolved issue.
///
/// Never quarantines or moves the database file. Transient lock/busy errors
/// (`SQLITE_BUSY` / `SQLITE_LOCKED`) are returned as `Err(...)` without updating
/// the throttle timestamp or reporting corruption.
pub fn run_throttled_integrity_check(
    store: &Store,
    now_unix_secs: i64,
    min_interval_secs: i64,
) -> StoreResult<IntegrityCheckOutcome> {
    if store.path().is_none() {
        return Ok(IntegrityCheckOutcome::Skipped);
    }

    if min_interval_secs > 0
        && let Some(raw) = store.get_setting(LAST_INTEGRITY_CHECK_SETTING_KEY)?
        && let Ok(last_ts) = raw.trim().parse::<i64>()
        && now_unix_secs >= last_ts
        && now_unix_secs.saturating_sub(last_ts) < min_interval_secs
    {
        return Ok(IntegrityCheckOutcome::Skipped);
    }

    match quick_check_store(store) {
        Ok(()) => {
            let _ = store.set_setting(LAST_INTEGRITY_CHECK_SETTING_KEY, &now_unix_secs.to_string());
            Ok(IntegrityCheckOutcome::Healthy)
        }
        Err(err) if is_locked_store_error(&err) => Err(err),
        Err(initial_err) => {
            let initial_finding = initial_err.to_string();
            match repair_store_indexes(store) {
                Ok(()) => match quick_check_store(store) {
                    Ok(()) => {
                        let _ = store.set_setting(
                            LAST_INTEGRITY_CHECK_SETTING_KEY,
                            &now_unix_secs.to_string(),
                        );
                        Ok(IntegrityCheckOutcome::Repaired { initial_finding })
                    }
                    Err(err) if is_locked_store_error(&err) => Err(err),
                    Err(after_err) => Ok(IntegrityCheckOutcome::NeedsUserAttention {
                        detail: format!(
                            "{initial_finding}; still failing after index rebuild ({after_err})"
                        ),
                    }),
                },
                Err(err) if is_locked_store_error(&err) => Err(err),
                Err(repair_err) => Ok(IntegrityCheckOutcome::NeedsUserAttention {
                    detail: format!(
                        "{initial_finding}; automatic index repair failed ({repair_err})"
                    ),
                }),
            }
        }
    }
}

/// Returns `true` when `err` indicates genuine on-disk SQLite corruption or a
/// non-SQLite file (`SQLITE_CORRUPT` or `SQLITE_NOTADB`).
///
/// Domain-level decoding errors ([`StoreError::Corrupt`]), transient lock/busy
/// errors (`SQLITE_BUSY` / `SQLITE_LOCKED`), schema version mismatches, and I/O
/// errors return `false` so they never trigger destructive quarantine of the
/// database.
#[must_use]
pub fn is_corrupt_store_error(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

/// Returns `true` when `err` indicates the SQLite file is locked/busy (`SQLITE_BUSY` /
/// `SQLITE_LOCKED`), which should be surfaced as an actionable error rather than quarantined.
#[must_use]
pub fn is_locked_store_error(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}
