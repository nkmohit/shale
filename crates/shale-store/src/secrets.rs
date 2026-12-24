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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::thread;
use std::time::{Duration, Instant};

use shale_core::{CoreError, CoreResult, SecretKey, SecretStore, SecretTransaction};

use crate::error::{StoreError, StoreResult};
#[cfg(feature = "system-keyring")]
use crate::split_secrets::{CredentialEntries, SplitSecretStore, too_long};

/// Service name under which all Shale secrets are registered with the OS keychain.
pub const KEYCHAIN_SERVICE: &str = "shale";

/// Default upper bound for the background OS keychain availability probe before
/// callers stop waiting and use volatile in-memory storage. A probe that answers
/// later still upgrades the [`DeferredSecretStore`] to the keychain.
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

/// Most UTF-16 code units that one OS credential can hold, if the platform has such a
/// limit. Windows allows `CRED_MAX_CREDENTIAL_BLOB_SIZE` (2,560) bytes, and `keyring`
/// stores passwords there as UTF-16.
#[cfg(feature = "system-keyring")]
const MAX_ENTRY_UTF16_UNITS: Option<usize> = if cfg!(windows) { Some(1280) } else { None };

/// OS keychain-backed [`SecretStore`] (macOS Keychain, Windows Credential
/// Manager, Linux D-Bus Secret Service).
///
/// On Windows, a secret too long for one credential is split across several.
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
        keyring::Entry::new(&self.service, account).map_err(|err| match err {
            // The name is all that is checked here; the secret is not known yet.
            keyring::Error::TooLong(_, limit) => CoreError::SecretAccountTooLong {
                max_bytes: limit as usize,
            },
            err => unavailable(format!("keychain entry error: {err}")),
        })
    }

    /// Like [`Self::entry`], for reading and deleting: `None` if the platform does not
    /// allow a name this long. No such credential can exist, so it is absent, and an
    /// error would block deleting whatever the account belongs to.
    fn existing_entry(&self, account: &str) -> CoreResult<Option<keyring::Entry>> {
        match self.entry(account) {
            Ok(entry) => Ok(Some(entry)),
            Err(CoreError::SecretAccountTooLong { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Runs `op` on this service's credentials, splitting long secrets where one
    /// credential cannot hold them.
    fn with_entries<T>(&self, op: impl FnOnce(&dyn SecretStore) -> CoreResult<T>) -> CoreResult<T> {
        let entries = KeychainEntries(self);
        match MAX_ENTRY_UTF16_UNITS {
            Some(max_units) => op(&SplitSecretStore::new(&entries, max_units)),
            None => op(&entries),
        }
    }
}

/// Maps a keyring failure to the [`SecretStore`] contract: `NoEntry` is a
/// normal "absent" outcome, everything else is an error.
#[cfg(feature = "system-keyring")]
fn map_keyring_error<T>(res: Result<T, keyring::Error>) -> CoreResult<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(keyring_error(e)),
    }
}

#[cfg(feature = "system-keyring")]
fn keyring_error(err: keyring::Error) -> CoreError {
    match err {
        keyring::Error::TooLong(what, limit) => too_long(&what, limit),
        err => unavailable(format!("keychain error: {err}")),
    }
}

#[cfg(feature = "system-keyring")]
impl SecretStore for KeyringSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.with_entries(|entries| entries.get(account))
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.with_entries(|entries| entries.set(account, secret))
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.with_entries(|entries| entries.delete(account))
    }
}

/// The OS credentials of a [`KeyringSecretStore`], one per account.
#[cfg(feature = "system-keyring")]
struct KeychainEntries<'a>(&'a KeyringSecretStore);

#[cfg(feature = "system-keyring")]
impl SecretStore for KeychainEntries<'_> {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let Some(entry) = self.0.existing_entry(account)? else {
            return Ok(None);
        };
        Ok(map_keyring_error(entry.get_password())?.map(SecretKey::new))
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        let entry = self.0.entry(account)?;
        entry.set_password(secret.expose()).map_err(keyring_error)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        let Some(entry) = self.0.existing_entry(account)? else {
            return Ok(());
        };
        map_keyring_error(entry.delete_credential()).map(|_| ())
    }
}

#[cfg(feature = "system-keyring")]
impl CredentialEntries for KeychainEntries<'_> {
    fn get_text(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let Some(entry) = self.0.existing_entry(account)? else {
            return Ok(None);
        };
        match entry.get_password() {
            Err(keyring::Error::BadEncoding(_)) => Ok(None),
            result => Ok(map_keyring_error(result)?.map(SecretKey::new)),
        }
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
        /// The OS keychain, or `None` while credentials live in
        /// [`ProbeInner::session_changes`] only.
        keychain: Option<Arc<dyn SecretStore>>,
        status: SecretBackendStatus,
    },
}

/// What happened when an OS keychain probe answered after its timeout, once
/// callers had already been moved to volatile session-only storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateProbeReport {
    /// Backend in effect from now on: `Keychain` if the probe succeeded, or
    /// `VolatileMemory` carrying the real probe error if it failed.
    pub status: SecretBackendStatus,
    /// Number of credentials entered during the wait and now saved in the keychain.
    pub saved_keys: usize,
    /// Account names (never values), sorted, whose new secrets the keychain
    /// rejected. Those secrets stay in effect for this session only.
    pub unsaved_accounts: Vec<String>,
    /// Account names, sorted, whose removal the keychain rejected. The session
    /// treats those secrets as removed, but they are still in the keychain.
    pub unremoved_accounts: Vec<String>,
}

type LateProbeObserver = Box<dyn FnOnce(LateProbeReport) + Send>;

#[derive(Default)]
struct LateProbe {
    report: Option<LateProbeReport>,
    observers: Vec<LateProbeObserver>,
}

struct ProbeInner {
    state: Mutex<ProbeState>,
    ready: Condvar,
    timeout: Duration,
    /// Changes made while the keychain was unavailable: `Some` is a stored
    /// credential and `None` a deletion. Deletions are recorded so that a key the
    /// user removed does not come back when a late probe exposes the keychain.
    /// After an upgrade this holds only changes that the keychain rejected.
    session_changes: Mutex<HashMap<String, Option<SecretKey>>>,
    /// Held shared by `set`, `delete` and [`SessionTransaction`], and exclusively
    /// while `session_changes` are moved to the keychain, so no write can slip
    /// between the replay and the switch to the keychain. Never held while waiting
    /// for the probe.
    ///
    /// Its holder can wait on an OS prompt, so never wait for this gate while
    /// holding a database connection.
    mutation_gate: RwLock<()>,
    late: Mutex<LateProbe>,
}

/// Locks `mutex`, ignoring poisoning: every critical section in this module
/// leaves its data consistent.
fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ProbeInner {
    fn new(state: ProbeState, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(state),
            ready: Condvar::new(),
            timeout,
            session_changes: Mutex::new(HashMap::new()),
            mutation_gate: RwLock::new(()),
            late: Mutex::new(LateProbe::default()),
        })
    }

    fn resolve(&self, keychain: Option<Arc<dyn SecretStore>>, status: SecretBackendStatus) {
        *lock_ignoring_poison(&self.state) = ProbeState::Resolved { keychain, status };
        self.ready.notify_all();
    }

    fn keychain(&self) -> Option<Arc<dyn SecretStore>> {
        match &*lock_ignoring_poison(&self.state) {
            ProbeState::Resolved { keychain, .. } => keychain.clone(),
            ProbeState::Pending { .. } => None,
        }
    }

    /// Applies the probe result, either as the first resolution or as a late one.
    fn finish_probe(&self, outcome: StoreResult<Arc<dyn SecretStore>>) {
        let (keychain, status) = match outcome {
            Ok(store) => (Some(store), SecretBackendStatus::Keychain),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "OS keychain unavailable; using volatile in-memory secret store"
                );
                let reason = err.to_string();
                (None, SecretBackendStatus::VolatileMemory { reason })
            }
        };

        {
            let mut guard = lock_ignoring_poison(&self.state);
            if matches!(*guard, ProbeState::Pending { .. }) {
                *guard = ProbeState::Resolved { keychain, status };
                self.ready.notify_all();
                return;
            }
        }

        // The timeout already moved callers to session-only storage.
        let report = match keychain {
            Some(keychain) => self.upgrade_to_keychain(keychain),
            None => {
                self.resolve(None, status.clone());
                LateProbeReport {
                    status,
                    saved_keys: 0,
                    unsaved_accounts: Vec::new(),
                    unremoved_accounts: Vec::new(),
                }
            }
        };
        let observers = {
            let mut late = lock_ignoring_poison(&self.late);
            late.report = Some(report.clone());
            std::mem::take(&mut late.observers)
        };
        for observer in observers {
            observer(report.clone());
        }
    }

    /// Replays session changes into `keychain`, then makes it the active backend.
    ///
    /// Keychain calls may block on an OS prompt, so the state lock (which the UI
    /// thread takes in `try_status`) is not held during the replay.
    fn upgrade_to_keychain(&self, keychain: Arc<dyn SecretStore>) -> LateProbeReport {
        let _exclusive = self
            .mutation_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let changes = lock_ignoring_poison(&self.session_changes).clone();
        let mut applied = Vec::new();
        let mut saved_keys = 0;
        let mut unsaved_accounts = Vec::new();
        let mut unremoved_accounts = Vec::new();
        for (account, change) in changes {
            let result = match &change {
                Some(secret) => keychain.set(&account, secret),
                None => keychain.delete(&account),
            };
            match result {
                Ok(()) => {
                    saved_keys += usize::from(change.is_some());
                    applied.push(account);
                }
                Err(err) => {
                    tracing::warn!(
                        account = %account,
                        error = %err,
                        "failed to move a session credential change to the OS keychain"
                    );
                    if change.is_some() {
                        unsaved_accounts.push(account);
                    } else {
                        unremoved_accounts.push(account);
                    }
                }
            }
        }
        unsaved_accounts.sort();
        unremoved_accounts.sort();

        // Switch backends before dropping the replayed changes: `get` looks at the
        // changes first, so every key stays readable throughout.
        self.resolve(Some(keychain), SecretBackendStatus::Keychain);
        let mut session_changes = lock_ignoring_poison(&self.session_changes);
        for account in &applied {
            session_changes.remove(account);
        }
        tracing::info!(
            saved_keys,
            unsaved = unsaved_accounts.len(),
            unremoved = unremoved_accounts.len(),
            "OS keychain became available after the probe timeout"
        );
        LateProbeReport {
            status: SecretBackendStatus::Keychain,
            saved_keys,
            unsaved_accounts,
            unremoved_accounts,
        }
    }
}

/// Non-blocking [`SecretStore`] handle that probes the OS keychain on a
/// background thread without ever stalling UI startup.
///
/// Callers wait for the probe up to a bounded timeout, then use volatile
/// session-only storage. If the probe succeeds later (for example because the
/// user took a while to answer an unlock prompt), changes made in the meantime
/// are moved to the keychain and it becomes the backend for the rest of the
/// session. Register with [`Self::on_late_probe`] to learn about that switch.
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
        let inner = ProbeInner::new(
            ProbeState::Pending {
                started_at: Instant::now(),
            },
            timeout,
        );

        let bg = Arc::clone(&inner);
        let spawned = thread::Builder::new()
            .name("shale-keychain-probe".to_owned())
            .spawn(move || bg.finish_probe(probe_fn()));

        if let Err(err) = spawned {
            inner.resolve(
                None,
                SecretBackendStatus::VolatileMemory {
                    reason: format!("failed to spawn keychain probe thread: {err}"),
                },
            );
        }

        Arc::new(Self { inner })
    }

    /// Constructs an already-settled volatile [`DeferredSecretStore`].
    #[must_use]
    pub fn volatile(reason: impl Into<String>) -> Arc<Self> {
        let inner = ProbeInner::new(
            ProbeState::Resolved {
                keychain: None,
                status: SecretBackendStatus::VolatileMemory {
                    reason: reason.into(),
                },
            },
            Duration::ZERO,
        );
        Arc::new(Self { inner })
    }

    /// Calls `observer` once if the probe answers after its timeout, or right
    /// away if that already happened. It is never called for a probe that
    /// answered in time.
    ///
    /// The observer runs on the probe thread (or on the caller's thread when it
    /// runs right away) and must not block.
    pub fn on_late_probe(&self, observer: impl FnOnce(LateProbeReport) + Send + 'static) {
        let mut late = lock_ignoring_poison(&self.inner.late);
        match late.report.clone() {
            Some(report) => {
                drop(late);
                observer(report);
            }
            None => late.observers.push(Box::new(observer)),
        }
    }

    /// Non-blocking status check: returns `Some(status)` once the probe has
    /// completed or exceeded its timeout, or `None` while still probing.
    ///
    /// A `VolatileMemory` status caused by the timeout changes to `Keychain` if
    /// the probe succeeds later.
    #[must_use]
    pub fn try_status(&self) -> Option<SecretBackendStatus> {
        let mut guard = lock_ignoring_poison(&self.inner.state);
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
        let mut guard = lock_ignoring_poison(&self.inner.state);
        loop {
            match &*guard {
                ProbeState::Resolved { status, .. } => return status.clone(),
                ProbeState::Pending { started_at } => {
                    let probe_deadline = *started_at + self.inner.timeout;
                    let now = Instant::now();
                    if now >= probe_deadline {
                        return self.settle_timeout_locked(&mut guard);
                    }
                    let remaining = probe_deadline.saturating_duration_since(now);
                    let (next_guard, _) = self
                        .inner
                        .ready
                        .wait_timeout(guard, remaining)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next_guard;
                }
            }
        }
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

    fn settle_timeout_locked(&self, guard: &mut ProbeState) -> SecretBackendStatus {
        let reason = format!(
            "OS keychain probe timed out after {} ms; if it responds later, Shale will switch to it, and changes made until then will replace what is stored there",
            self.inner.timeout.as_millis()
        );
        tracing::warn!(reason = %reason, "using volatile in-memory secret store");
        let status = SecretBackendStatus::VolatileMemory { reason };
        *guard = ProbeState::Resolved {
            keychain: None,
            status: status.clone(),
        };
        self.inner.ready.notify_all();
        status
    }

    /// Resolves into a [`ResolvedSecretStore`] once the background probe completes
    /// or reaches its timeout.
    ///
    /// The status is a snapshot. The store keeps following this handle, so it
    /// also moves to the keychain if the probe succeeds after the timeout.
    #[must_use]
    pub fn wait_resolved(&self) -> ResolvedSecretStore {
        let status = self.wait_status();
        let store = Arc::new(Self {
            inner: Arc::clone(&self.inner),
        });
        ResolvedSecretStore::new(store, status)
    }

    /// Waits for the probe, then applies one change (`None` deletes) to the
    /// active backend.
    fn apply_change(&self, account: &str, change: Option<&SecretKey>) -> CoreResult<()> {
        let _ = self.wait_status();
        // Taken only after the wait, and the backend is read under it: a late probe
        // needs the gate exclusively to switch backends.
        let _shared = self
            .inner
            .mutation_gate
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(keychain) = self.inner.keychain() else {
            lock_ignoring_poison(&self.inner.session_changes)
                .insert(account.to_owned(), change.cloned());
            return Ok(());
        };
        match change {
            Some(secret) => keychain.set(account, secret)?,
            None => keychain.delete(account)?,
        }
        // The keychain is now authoritative for an account it rejected earlier.
        lock_ignoring_poison(&self.inner.session_changes).remove(account);
        Ok(())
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
        let _ = self.wait_status();
        // Changes first, backend second: see `ProbeInner::upgrade_to_keychain`.
        let change = lock_ignoring_poison(&self.inner.session_changes)
            .get(account)
            .cloned();
        if let Some(change) = change {
            return Ok(change);
        }
        match self.inner.keychain() {
            Some(keychain) => keychain.get(account),
            None => Ok(None),
        }
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.apply_change(account, Some(secret))
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.apply_change(account, None)
    }

    fn persist_session_change(&self, account: &str) -> CoreResult<()> {
        let _ = self.wait_status();
        if !lock_ignoring_poison(&self.inner.session_changes).contains_key(account) {
            return Ok(());
        }
        // Exclusive, unlike a normal write: a newer value saved at the same time
        // must not be overwritten by the older one that is moved here.
        let _exclusive = self
            .inner
            .mutation_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(keychain) = self.inner.keychain() else {
            // Recorded already, and replayed if a late probe succeeds.
            return Ok(());
        };
        let change = lock_ignoring_poison(&self.inner.session_changes)
            .get(account)
            .cloned();
        match &change {
            Some(Some(secret)) => keychain.set(account, secret)?,
            Some(None) => keychain.delete(account)?,
            None => return Ok(()),
        }
        lock_ignoring_poison(&self.inner.session_changes).remove(account);
        Ok(())
    }

    fn is_session_only(&self, account: &str) -> bool {
        matches!(
            lock_ignoring_poison(&self.inner.session_changes).get(account),
            Some(Some(_))
        )
    }

    fn may_miss_saved_secret(&self, account: &str) -> bool {
        let _ = self.wait_status();
        // What was set or removed in this session is known without the keychain.
        !lock_ignoring_poison(&self.inner.session_changes).contains_key(account)
            && self.inner.keychain().is_none()
    }

    fn begin_transaction(&self) -> Option<Box<dyn SecretTransaction + '_>> {
        let _ = self.wait_status();
        let shared = self
            .inner
            .mutation_gate
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if self.inner.keychain().is_some() {
            // Prior values are visible, and the backend never changes again.
            return None;
        }
        Some(Box::new(SessionTransaction {
            inner: &self.inner,
            _shared: shared,
            previous: Vec::new(),
        }))
    }
}

/// Undoable changes to [`ProbeInner::session_changes`].
///
/// Rolling back restores what was recorded for each account, including that
/// nothing was, so a later upgrade leaves the keychain entry alone. Holding the
/// mutation gate keeps a late probe from replaying changes that may be undone.
struct SessionTransaction<'a> {
    inner: &'a ProbeInner,
    _shared: RwLockReadGuard<'a, ()>,
    /// Entries replaced by this transaction, oldest first. The outer `Option` is
    /// `None` if the account had no recorded change.
    previous: Vec<(String, Option<Option<SecretKey>>)>,
}

impl SessionTransaction<'_> {
    fn record(&mut self, account: &str, change: Option<SecretKey>) {
        let previous =
            lock_ignoring_poison(&self.inner.session_changes).insert(account.to_owned(), change);
        self.previous.push((account.to_owned(), previous));
    }
}

impl SecretTransaction for SessionTransaction<'_> {
    fn set(&mut self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.record(account, Some(secret.clone()));
        Ok(())
    }

    fn delete(&mut self, account: &str) -> CoreResult<()> {
        self.record(account, None);
        Ok(())
    }

    fn rollback(self: Box<Self>) {
        let mut changes = lock_ignoring_poison(&self.inner.session_changes);
        for (account, previous) in self.previous.iter().rev() {
            match previous {
                Some(change) => changes.insert(account.clone(), change.clone()),
                None => changes.remove(account),
            };
        }
    }
}

/// Probes OS keychain health on a background thread with a bounded `timeout`,
/// returning a [`ResolvedSecretStore`] with explicit [`SecretBackendStatus`].
#[must_use]
pub fn probe_secret_store_with_timeout(timeout: Duration) -> ResolvedSecretStore {
    let deferred = DeferredSecretStore::spawn_probe_with_timeout(timeout);
    deferred.wait_resolved()
}

// Backwards-compatible re-exports for callers importing SQLite integrity and
// WAL maintenance helpers from `shale_store::secrets`.
pub use crate::integrity::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, IntegrityCheckCancel, IntegrityCheckOutcome,
    LAST_INTEGRITY_CHECK_SETTING_KEY, WalCheckpointReport, checkpoint_store_wal,
    is_corrupt_store_error, is_interrupted_store_error, is_locked_store_error,
    quick_check_readonly_path, quick_check_store, repair_store_indexes,
    run_throttled_integrity_check, run_throttled_integrity_check_weak,
};
