//! [`SecretStore`] implementations: an in-memory store for tests and headless
//! environments, and an OS keychain store behind the `system-keyring` feature.
//!
//! On Linux, `KeyringSecretStore` connects directly to the session D-Bus
//! Secret Service (GNOME Keyring or KWallet) through `oo7::dbus::Service`,
//! reusing the `oo7` crate already linked by GPUI rather than pulling a
//! duplicate `secret-service` / `zbus` / crypto stack while preserving existing
//! Secret Service credentials across both native and sandboxed installations. A
//! Secret Service daemon must be running on the session bus. When the startup
//! probe cannot reach one, callers fall back to [`MemorySecretStore`]. That
//! store is volatile: entries are discarded when the process exits and are
//! never written to disk.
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

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    fn entry(&self, account: &str) -> CoreResult<keyring::Entry> {
        keyring::Entry::new(&self.service, account)
            .map_err(|e| unavailable(format!("keychain entry error: {e}")))
    }
}

/// Maps a keyring failure to the [`SecretStore`] contract: `NoEntry` is a
/// normal "absent" outcome, everything else is an availability error.
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
fn map_keyring_error<T>(res: Result<T, keyring::Error>) -> CoreResult<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(unavailable(format!("keychain error: {e}"))),
    }
}

#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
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

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
const DEFAULT_KEYRING_TARGET: &str = "default";

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
async fn oo7_open_default_collection() -> CoreResult<oo7::dbus::Collection> {
    // Always connect directly to the session D-Bus Secret Service rather than
    // calling `oo7::Keyring::new()`, which switches sandboxed installations
    // (Flatpak/Snap) to a separate portal-backed file keyring and would make
    // credentials written by earlier `keyring`-backed releases appear lost.
    let service = oo7::dbus::Service::new()
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    oo7_unlock_default_collection(&service).await
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
async fn oo7_unlock_default_collection(
    service: &oo7::dbus::Service,
) -> CoreResult<oo7::dbus::Collection> {
    let collection = service
        .default_collection()
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    collection
        .unlock(None)
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    Ok(collection)
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
async fn oo7_resolve_item(
    collection: &oo7::dbus::Collection,
    service: &str,
    account: &str,
) -> CoreResult<Option<oo7::dbus::Item>> {
    // Primary lookup: exact `(service, username, target = "default")`, matching
    // `keyring` v3's default target so credentials stored under another target
    // in the default collection are never selected, overwritten, or deleted.
    let default_attrs = [
        ("service", service),
        ("username", account),
        ("target", DEFAULT_KEYRING_TARGET),
    ];
    let mut default_items = collection
        .search_items(&default_attrs)
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    match default_items.len() {
        1 => return Ok(default_items.pop()),
        n if n > 1 => {
            return Err(unavailable(format!(
                "keychain error: ambiguous credential match ({n} items for service '{service}', account '{account}', target '{DEFAULT_KEYRING_TARGET}')"
            )));
        }
        _ => {}
    }

    // Legacy fallback: an unambiguous targetless item (`keyring` v1 or
    // third-party Secret Service item stored in the default collection without
    // a `target` attribute). Items with an explicit non-default `target` are
    // ignored and left untouched.
    let legacy_attrs = [("service", service), ("username", account)];
    let candidates = collection
        .search_items(&legacy_attrs)
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    let mut targetless = Vec::new();
    for item in candidates {
        let attrs = item
            .attributes()
            .await
            .map_err(|e| unavailable(format!("keychain error: {e}")))?;
        if !attrs.contains_key("target") {
            targetless.push(item);
        }
    }
    match targetless.len() {
        0 => Ok(None),
        1 => Ok(targetless.pop()),
        n => Err(unavailable(format!(
            "keychain error: ambiguous legacy credential match ({n} targetless items for service '{service}', account '{account}')"
        ))),
    }
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
async fn oo7_get(
    collection: &oo7::dbus::Collection,
    service: &str,
    account: &str,
) -> CoreResult<Option<SecretKey>> {
    let Some(item) = oo7_resolve_item(collection, service, account).await? else {
        return Ok(None);
    };
    item.unlock(None)
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    let secret = item
        .secret()
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    let text = secret
        .as_str()
        .ok_or_else(|| unavailable("keychain error: stored secret is not valid UTF-8"))?;
    Ok(Some(SecretKey::new(text.to_owned())))
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
async fn oo7_set(
    collection: &oo7::dbus::Collection,
    service: &str,
    account: &str,
    secret: &SecretKey,
) -> CoreResult<()> {
    if let Some(item) = oo7_resolve_item(collection, service, account).await? {
        item.unlock(None)
            .await
            .map_err(|e| unavailable(format!("keychain error: {e}")))?;
        item.set_secret(oo7::Secret::text(secret.expose()))
            .await
            .map_err(|e| unavailable(format!("keychain error: {e}")))?;
        return Ok(());
    }

    let label = format!("Password for '{account}' on '{service}'");
    let create_attrs = [
        ("service", service),
        ("username", account),
        ("target", DEFAULT_KEYRING_TARGET),
        ("application", "shale"),
    ];
    collection
        .create_item(
            &label,
            &create_attrs,
            oo7::Secret::text(secret.expose()),
            true,
            None,
        )
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    Ok(())
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
async fn oo7_delete(
    collection: &oo7::dbus::Collection,
    service: &str,
    account: &str,
) -> CoreResult<()> {
    let Some(item) = oo7_resolve_item(collection, service, account).await? else {
        return Ok(());
    };
    item.unlock(None)
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))?;
    item.delete(None)
        .await
        .map_err(|e| unavailable(format!("keychain error: {e}")))
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
impl SecretStore for KeyringSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        futures::executor::block_on(async {
            let collection = oo7_open_default_collection().await?;
            oo7_get(&collection, &self.service, account).await
        })
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        futures::executor::block_on(async {
            let collection = oo7_open_default_collection().await?;
            oo7_set(&collection, &self.service, account, secret).await
        })
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        futures::executor::block_on(async {
            let collection = oo7_open_default_collection().await?;
            oo7_delete(&collection, &self.service, account).await
        })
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

// Backwards-compatible re-exports for callers importing SQLite integrity and
// WAL maintenance helpers from `shale_store::secrets`.
pub use crate::integrity::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, IntegrityCheckCancel, IntegrityCheckOutcome,
    LAST_INTEGRITY_CHECK_SETTING_KEY, WalCheckpointReport, checkpoint_store_wal,
    is_corrupt_store_error, is_interrupted_store_error, is_locked_store_error,
    quick_check_readonly_path, quick_check_store, repair_store_indexes,
    run_throttled_integrity_check, run_throttled_integrity_check_weak,
};

#[cfg(all(
    test,
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
mod oo7_tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};

    use oo7::zbus::{self, OwnedObjectPath, OwnedVariant, Variant};
    use shale_core::{CoreError, SecretKey, SecretStore};

    use super::{
        DEFAULT_KEYRING_TARGET, KEYCHAIN_SERVICE, KeyringSecretStore, default_secret_store,
        oo7_delete, oo7_get, oo7_set, oo7_unlock_default_collection,
    };

    const SECRET_SERVICE_NAME: &str = "org.freedesktop.secrets";
    const SERVICE_PATH: &str = "/org/freedesktop/secrets";
    const SESSION_PATH: &str = "/org/freedesktop/secrets/session/s1";
    const DEFAULT_COLLECTION_PATH: &str = "/org/freedesktop/secrets/collection/default";
    const NO_PROMPT_PATH: &str = "/";
    const CHILD_MODE_ENV: &str = "SHALE_OO7_PRODUCTION_CHILD_MODE";

    struct PrivateSessionBus {
        address: String,
        child: Child,
    }

    impl PrivateSessionBus {
        fn start() -> Self {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--print-address=1", "--nofork"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn private dbus-daemon for Secret Service test");
            let stdout = child.stdout.take().expect("dbus-daemon stdout pipe");
            let mut reader = BufReader::new(stdout);
            let mut address = String::new();
            reader
                .read_line(&mut address)
                .expect("read dbus-daemon session address");
            let address = address.trim().to_owned();
            assert!(
                !address.is_empty(),
                "dbus-daemon did not print a session bus address"
            );
            Self { address, child }
        }
    }

    impl Drop for PrivateSessionBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[derive(Clone, Debug)]
    struct StoredItem {
        path: OwnedObjectPath,
        label: String,
        attributes: HashMap<String, String>,
        secret: Vec<u8>,
        content_type: String,
        locked: bool,
    }

    #[derive(Default)]
    struct SecretServiceState {
        next_id: u64,
        collection_locked: bool,
        open_session_calls: usize,
        items: Vec<StoredItem>,
    }

    type SharedState = Arc<Mutex<SecretServiceState>>;

    struct MockService {
        state: SharedState,
    }

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Service", crate = "oo7::zbus")]
    impl MockService {
        fn open_session(
            &self,
            algorithm: String,
            _input: OwnedVariant,
        ) -> Result<(OwnedVariant, OwnedObjectPath), zbus::fdo::Error> {
            if algorithm != "plain" {
                return Err(zbus::fdo::Error::NotSupported(format!(
                    "mock service uses plain sessions, not {algorithm}"
                )));
            }
            let mut guard = self.state.lock().expect("lock mock secret service");
            guard.open_session_calls += 1;
            let empty = OwnedVariant::try_from(Variant::from(""))
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            let session = OwnedObjectPath::try_from(SESSION_PATH)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            Ok((empty, session))
        }

        fn read_alias(&self, name: String) -> Result<OwnedObjectPath, zbus::fdo::Error> {
            let path = if name == "default" {
                DEFAULT_COLLECTION_PATH
            } else {
                NO_PROMPT_PATH
            };
            OwnedObjectPath::try_from(path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }

        fn unlock(
            &self,
            objects: Vec<OwnedObjectPath>,
        ) -> Result<(Vec<OwnedObjectPath>, OwnedObjectPath), zbus::fdo::Error> {
            let mut guard = self.state.lock().expect("lock mock secret service");
            for path in &objects {
                if path.as_str() == DEFAULT_COLLECTION_PATH {
                    guard.collection_locked = false;
                }
                for item in &mut guard.items {
                    if item.path == *path {
                        item.locked = false;
                    }
                }
            }
            let prompt = OwnedObjectPath::try_from(NO_PROMPT_PATH)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            Ok((objects, prompt))
        }
    }

    struct MockSession;

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Session", crate = "oo7::zbus")]
    impl MockSession {
        fn close(&self) {}
    }

    struct MockCollection {
        state: SharedState,
    }

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Collection", crate = "oo7::zbus")]
    impl MockCollection {
        #[zbus(property)]
        fn locked(&self) -> bool {
            self.state
                .lock()
                .expect("lock mock secret service")
                .collection_locked
        }

        #[zbus(property)]
        fn items(&self) -> Vec<OwnedObjectPath> {
            let guard = self.state.lock().expect("lock mock secret service");
            if guard.collection_locked {
                return Vec::new();
            }
            guard.items.iter().map(|i| i.path.clone()).collect()
        }

        fn search_items(&self, attributes: HashMap<String, String>) -> Vec<OwnedObjectPath> {
            let guard = self.state.lock().expect("lock mock secret service");
            if guard.collection_locked {
                return Vec::new();
            }
            guard
                .items
                .iter()
                .filter(|item| {
                    attributes
                        .iter()
                        .all(|(k, v)| item.attributes.get(k) == Some(v))
                })
                .map(|item| item.path.clone())
                .collect()
        }

        async fn create_item(
            &self,
            #[zbus(object_server)] server: &zbus::ObjectServer,
            mut properties: HashMap<String, OwnedVariant>,
            secret: (OwnedObjectPath, Vec<u8>, Vec<u8>, String),
            replace: bool,
        ) -> Result<(OwnedObjectPath, OwnedObjectPath), zbus::fdo::Error> {
            let label = properties
                .remove("org.freedesktop.Secret.Item.Label")
                .ok_or_else(|| zbus::fdo::Error::InvalidArgs("missing item label".to_owned()))
                .and_then(|v| {
                    String::try_from(v).map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))
                })?;
            let attributes = properties
                .remove("org.freedesktop.Secret.Item.Attributes")
                .ok_or_else(|| zbus::fdo::Error::InvalidArgs("missing item attributes".to_owned()))
                .and_then(|v| {
                    HashMap::<String, String>::try_from(v)
                        .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))
                })?;

            let prompt = OwnedObjectPath::try_from(NO_PROMPT_PATH)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

            let (item_path, newly_created) = {
                let mut guard = self.state.lock().expect("lock mock secret service");
                if replace
                    && let Some(existing) = guard
                        .items
                        .iter_mut()
                        .find(|item| item.attributes == attributes)
                {
                    existing.label = label;
                    existing.secret = secret.2;
                    existing.content_type = secret.3;
                    existing.locked = false;
                    (existing.path.clone(), false)
                } else {
                    guard.next_id += 1;
                    let path = OwnedObjectPath::try_from(format!(
                        "{DEFAULT_COLLECTION_PATH}/item_{}",
                        guard.next_id
                    ))
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
                    guard.items.push(StoredItem {
                        path: path.clone(),
                        label,
                        attributes,
                        secret: secret.2,
                        content_type: secret.3,
                        locked: false,
                    });
                    (path, true)
                }
            };

            if newly_created {
                server
                    .at(
                        &item_path,
                        MockItem {
                            path: item_path.clone(),
                            state: Arc::clone(&self.state),
                        },
                    )
                    .await
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            }

            Ok((item_path, prompt))
        }
    }

    struct MockItem {
        path: OwnedObjectPath,
        state: SharedState,
    }

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Item", crate = "oo7::zbus")]
    impl MockItem {
        #[zbus(property)]
        fn attributes(&self) -> HashMap<String, String> {
            let guard = self.state.lock().expect("lock mock secret service");
            guard
                .items
                .iter()
                .find(|item| item.path == self.path)
                .map(|item| item.attributes.clone())
                .unwrap_or_default()
        }

        #[zbus(property)]
        fn label(&self) -> String {
            let guard = self.state.lock().expect("lock mock secret service");
            guard
                .items
                .iter()
                .find(|item| item.path == self.path)
                .map(|item| item.label.clone())
                .unwrap_or_default()
        }

        #[zbus(property)]
        fn locked(&self) -> bool {
            let guard = self.state.lock().expect("lock mock secret service");
            guard
                .items
                .iter()
                .find(|item| item.path == self.path)
                .is_some_and(|item| item.locked)
        }

        fn get_secret(
            &self,
            session: OwnedObjectPath,
        ) -> Result<(OwnedObjectPath, Vec<u8>, Vec<u8>, String), zbus::fdo::Error> {
            let guard = self.state.lock().expect("lock mock secret service");
            let item = guard
                .items
                .iter()
                .find(|item| item.path == self.path)
                .ok_or_else(|| zbus::fdo::Error::UnknownObject("item deleted".to_owned()))?;
            if item.locked {
                return Err(zbus::fdo::Error::Failed("item is locked".to_owned()));
            }
            Ok((
                session,
                Vec::new(),
                item.secret.clone(),
                item.content_type.clone(),
            ))
        }

        fn set_secret(
            &self,
            secret: (OwnedObjectPath, Vec<u8>, Vec<u8>, String),
        ) -> Result<(), zbus::fdo::Error> {
            let mut guard = self.state.lock().expect("lock mock secret service");
            let item = guard
                .items
                .iter_mut()
                .find(|item| item.path == self.path)
                .ok_or_else(|| zbus::fdo::Error::UnknownObject("item deleted".to_owned()))?;
            if item.locked {
                return Err(zbus::fdo::Error::Failed("item is locked".to_owned()));
            }
            item.secret = secret.2;
            item.content_type = secret.3;
            Ok(())
        }

        async fn delete(
            &self,
            #[zbus(object_server)] server: &zbus::ObjectServer,
        ) -> Result<OwnedObjectPath, zbus::fdo::Error> {
            {
                let mut guard = self.state.lock().expect("lock mock secret service");
                guard.items.retain(|item| item.path != self.path);
            }
            let _ = server.remove::<Self, _>(&self.path).await;
            OwnedObjectPath::try_from(NO_PROMPT_PATH)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }
    }

    struct MockSecretServiceHarness {
        bus: PrivateSessionBus,
        server_conn: zbus::Connection,
        state: SharedState,
    }

    impl MockSecretServiceHarness {
        async fn start() -> Self {
            let bus = PrivateSessionBus::start();
            let state = Arc::new(Mutex::new(SecretServiceState {
                next_id: 0,
                collection_locked: true,
                open_session_calls: 0,
                items: Vec::new(),
            }));
            let server_conn = zbus::connection::Builder::address(bus.address.as_str())
                .name(SECRET_SERVICE_NAME)
                .serve_at(
                    SERVICE_PATH,
                    MockService {
                        state: Arc::clone(&state),
                    },
                )
                .serve_at(SESSION_PATH, MockSession)
                .serve_at(
                    DEFAULT_COLLECTION_PATH,
                    MockCollection {
                        state: Arc::clone(&state),
                    },
                )
                .build()
                .await
                .expect("start mock org.freedesktop.secrets service");
            Self {
                bus,
                server_conn,
                state,
            }
        }

        async fn open_collection(&self) -> oo7::dbus::Collection {
            let client_conn = zbus::connection::Builder::address(self.bus.address.as_str())
                .build()
                .await
                .expect("connect test client to private D-Bus session");
            let service = oo7::dbus::Service::new_with_connection(&client_conn)
                .await
                .expect("open oo7 D-Bus Secret Service");
            oo7_unlock_default_collection(&service)
                .await
                .expect("unlock default collection")
        }

        async fn seed_item(&self, label: &str, attrs: &[(&str, &str)], secret: &str, locked: bool) {
            let path = {
                let mut guard = self.state.lock().expect("lock mock secret service");
                guard.next_id += 1;
                let path = OwnedObjectPath::try_from(format!(
                    "{DEFAULT_COLLECTION_PATH}/item_{}",
                    guard.next_id
                ))
                .expect("valid item path");
                guard.items.push(StoredItem {
                    path: path.clone(),
                    label: label.to_owned(),
                    attributes: attrs
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                    secret: secret.as_bytes().to_vec(),
                    content_type: "text/plain".to_owned(),
                    locked,
                });
                path
            };
            self.server_conn
                .object_server()
                .at(
                    &path,
                    MockItem {
                        path: path.clone(),
                        state: Arc::clone(&self.state),
                    },
                )
                .await
                .expect("register seeded item on mock D-Bus server");
        }

        fn snapshot_items(&self) -> Vec<(HashMap<String, String>, String)> {
            let guard = self.state.lock().expect("lock mock secret service");
            guard
                .items
                .iter()
                .map(|item| {
                    (
                        item.attributes.clone(),
                        String::from_utf8(item.secret.clone()).expect("utf-8 test secret"),
                    )
                })
                .collect()
        }

        fn open_session_calls(&self) -> usize {
            self.state
                .lock()
                .expect("lock mock secret service")
                .open_session_calls
        }
    }

    #[test]
    fn oo7_roundtrip_updates_legacy_keyring_items_and_deletes_cleanly() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            let collection = harness.open_collection().await;

            // Absent entry returns Ok(None), deleting absent entry is a no-op.
            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            oo7_delete(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();

            // Simulate a locked credential previously written by `keyring` v3's
            // secret-service backend (`target = "default"`, `application = "rust-keyring"`).
            harness
                .seed_item(
                    "Legacy item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", DEFAULT_KEYRING_TARGET),
                        ("application", "rust-keyring"),
                    ],
                    "sk-legacy-123",
                    true,
                )
                .await;

            let loaded = oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap()
                .expect("legacy item must remain readable");
            assert_eq!(loaded.expose(), "sk-legacy-123");

            // Updating must overwrite in place rather than leaving a stale duplicate.
            oo7_set(
                &collection,
                KEYCHAIN_SERVICE,
                "provider:openai",
                &SecretKey::new("sk-updated-456"),
            )
            .await
            .unwrap();
            assert_eq!(
                harness.snapshot_items().len(),
                1,
                "in-place update must not create a duplicate item"
            );
            let updated = oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap()
                .expect("updated item must exist");
            assert_eq!(updated.expose(), "sk-updated-456");

            // Creating a brand-new item works and isolates by account name.
            oo7_set(
                &collection,
                KEYCHAIN_SERVICE,
                "provider:anthropic",
                &SecretKey::new("sk-ant-789"),
            )
            .await
            .unwrap();
            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:anthropic")
                    .await
                    .unwrap()
                    .expect("anthropic item")
                    .expose(),
                "sk-ant-789"
            );

            // Deleting one account leaves others intact.
            oo7_delete(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:anthropic")
                    .await
                    .unwrap()
                    .expect("anthropic item still present")
                    .expose(),
                "sk-ant-789"
            );
        });
    }

    #[test]
    fn oo7_multiple_targets_update_and_delete_preserve_other_targets() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            let collection = harness.open_collection().await;

            // Insert the non-default target FIRST so a naive targetless lookup
            // would wrongly select or delete it before the default-target item.
            harness
                .seed_item(
                    "Staging target item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", "staging"),
                        ("application", "rust-keyring"),
                    ],
                    "sk-staging-keep",
                    false,
                )
                .await;
            harness
                .seed_item(
                    "Default target item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", DEFAULT_KEYRING_TARGET),
                        ("application", "rust-keyring"),
                    ],
                    "sk-default-v1",
                    false,
                )
                .await;

            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap()
                    .expect("default target must be selected")
                    .expose(),
                "sk-default-v1"
            );

            // Updating the default entry leaves the second target untouched.
            oo7_set(
                &collection,
                KEYCHAIN_SERVICE,
                "provider:openai",
                &SecretKey::new("sk-default-v2"),
            )
            .await
            .unwrap();
            let snapshot = harness.snapshot_items();
            assert_eq!(snapshot.len(), 2);
            assert!(snapshot.iter().any(|(attrs, secret)| {
                attrs.get("target").map(String::as_str) == Some("staging")
                    && secret == "sk-staging-keep"
            }));
            assert!(snapshot.iter().any(|(attrs, secret)| {
                attrs.get("target").map(String::as_str) == Some(DEFAULT_KEYRING_TARGET)
                    && secret == "sk-default-v2"
            }));

            // Deleting the default entry removes ONLY that single item.
            oo7_delete(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            let after_delete = harness.snapshot_items();
            assert_eq!(after_delete.len(), 1);
            assert_eq!(
                after_delete[0].0.get("target").map(String::as_str),
                Some("staging")
            );
            assert_eq!(after_delete[0].1, "sk-staging-keep");

            // With only the non-default target remaining, get returns None,
            // delete is a no-op, and set creates a fresh default-target item
            // without touching the non-default target.
            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            oo7_delete(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            assert_eq!(harness.snapshot_items().len(), 1);

            oo7_set(
                &collection,
                KEYCHAIN_SERVICE,
                "provider:openai",
                &SecretKey::new("sk-default-v3"),
            )
            .await
            .unwrap();
            let recreated = harness.snapshot_items();
            assert_eq!(recreated.len(), 2);
            assert!(recreated.iter().any(|(attrs, secret)| {
                attrs.get("target").map(String::as_str) == Some("staging")
                    && secret == "sk-staging-keep"
            }));
            assert!(recreated.iter().any(|(attrs, secret)| {
                attrs.get("target").map(String::as_str) == Some(DEFAULT_KEYRING_TARGET)
                    && secret == "sk-default-v3"
            }));
        });
    }

    #[test]
    fn oo7_targetless_legacy_fallback_preserves_other_targets() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            let collection = harness.open_collection().await;

            harness
                .seed_item(
                    "Other target item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", "secondary"),
                    ],
                    "sk-secondary-keep",
                    false,
                )
                .await;
            // Legacy keyring v1 / third-party item without a `target` attribute.
            harness
                .seed_item(
                    "Legacy targetless item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("application", "rust-keyring"),
                    ],
                    "sk-legacy-targetless-v1",
                    true,
                )
                .await;

            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap()
                    .expect("unambiguous targetless legacy item must be readable")
                    .expose(),
                "sk-legacy-targetless-v1"
            );

            oo7_set(
                &collection,
                KEYCHAIN_SERVICE,
                "provider:openai",
                &SecretKey::new("sk-legacy-targetless-v2"),
            )
            .await
            .unwrap();
            let after_update = harness.snapshot_items();
            assert_eq!(after_update.len(), 2);
            assert!(after_update.iter().any(|(attrs, secret)| {
                attrs.get("target").map(String::as_str) == Some("secondary")
                    && secret == "sk-secondary-keep"
            }));
            assert!(after_update.iter().any(|(attrs, secret)| {
                !attrs.contains_key("target") && secret == "sk-legacy-targetless-v2"
            }));

            // Deleting removes ONLY the targetless legacy item and keeps `secondary`.
            oo7_delete(&collection, KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            let after_delete = harness.snapshot_items();
            assert_eq!(after_delete.len(), 1);
            assert_eq!(
                after_delete[0].0.get("target").map(String::as_str),
                Some("secondary")
            );
            assert_eq!(after_delete[0].1, "sk-secondary-keep");
            assert_eq!(
                oo7_get(&collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
        });
    }

    #[test]
    fn oo7_ambiguous_default_and_legacy_matches_fail_safely() {
        futures::executor::block_on(async {
            // Case 1: Two items with `target = "default"` must fail safely on get/set/delete.
            let default_harness = MockSecretServiceHarness::start().await;
            let default_collection = default_harness.open_collection().await;

            default_harness
                .seed_item(
                    "Default A",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", DEFAULT_KEYRING_TARGET),
                        ("application", "rust-keyring"),
                    ],
                    "sk-default-a",
                    false,
                )
                .await;
            default_harness
                .seed_item(
                    "Default B",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", DEFAULT_KEYRING_TARGET),
                        ("application", "shale"),
                    ],
                    "sk-default-b",
                    false,
                )
                .await;

            for err in [
                oo7_get(&default_collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("ambiguous default get must fail"),
                oo7_set(
                    &default_collection,
                    KEYCHAIN_SERVICE,
                    "provider:openai",
                    &SecretKey::new("sk-should-not-write"),
                )
                .await
                .expect_err("ambiguous default set must fail"),
                oo7_delete(&default_collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("ambiguous default delete must fail"),
            ] {
                assert!(
                    matches!(err, CoreError::SecretStoreUnavailable(ref msg) if msg.contains("ambiguous")),
                    "expected ambiguous unavailable error, got {err:?}"
                );
            }
            let default_after = default_harness.snapshot_items();
            assert_eq!(default_after.len(), 2);
            assert!(default_after.iter().any(|(_, s)| s == "sk-default-a"));
            assert!(default_after.iter().any(|(_, s)| s == "sk-default-b"));

            // Case 2: Two targetless legacy items (no `target = "default"` item) must
            // fail safely without touching either legacy item or a sibling target.
            let legacy_harness = MockSecretServiceHarness::start().await;
            let legacy_collection = legacy_harness.open_collection().await;

            legacy_harness
                .seed_item(
                    "Legacy A",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("application", "tool-a"),
                    ],
                    "sk-legacy-a",
                    false,
                )
                .await;
            legacy_harness
                .seed_item(
                    "Legacy B",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("application", "tool-b"),
                    ],
                    "sk-legacy-b",
                    false,
                )
                .await;
            legacy_harness
                .seed_item(
                    "Staging",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", "staging"),
                    ],
                    "sk-staging",
                    false,
                )
                .await;

            for err in [
                oo7_get(&legacy_collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("ambiguous legacy get must fail"),
                oo7_set(
                    &legacy_collection,
                    KEYCHAIN_SERVICE,
                    "provider:openai",
                    &SecretKey::new("sk-should-not-write"),
                )
                .await
                .expect_err("ambiguous legacy set must fail"),
                oo7_delete(&legacy_collection, KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("ambiguous legacy delete must fail"),
            ] {
                assert!(
                    matches!(err, CoreError::SecretStoreUnavailable(ref msg) if msg.contains("ambiguous")),
                    "expected ambiguous legacy unavailable error, got {err:?}"
                );
            }
            let legacy_after = legacy_harness.snapshot_items();
            assert_eq!(legacy_after.len(), 3);
            assert!(legacy_after.iter().any(|(_, s)| s == "sk-legacy-a"));
            assert!(legacy_after.iter().any(|(_, s)| s == "sk-legacy-b"));
            assert!(legacy_after.iter().any(|(_, s)| s == "sk-staging"));
        });
    }

    #[test]
    fn oo7_production_backend_selection_uses_session_dbus_secret_service() {
        let current_exe = std::env::current_exe().expect("resolve current test binary");

        // 1. With a session D-Bus Secret Service running (and NO portal service),
        // the production `default_secret_store()` and `KeyringSecretStore` path
        // connects directly to `org.freedesktop.secrets`, preserves pre-existing
        // legacy credentials, and leaves sibling targets intact.
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            harness
                .seed_item(
                    "Existing keyring v3 item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", DEFAULT_KEYRING_TARGET),
                        ("application", "rust-keyring"),
                    ],
                    "sk-existing-dbus-account",
                    true,
                )
                .await;
            harness
                .seed_item(
                    "Other target item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", "secondary"),
                        ("application", "rust-keyring"),
                    ],
                    "sk-secondary-intact",
                    false,
                )
                .await;

            let output = Command::new(&current_exe)
                .args([
                    "--exact",
                    "secrets::oo7_tests::production_backend_selection_child_probe",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DBUS_SESSION_BUS_ADDRESS", &harness.bus.address)
                .env(CHILD_MODE_ENV, "with_secret_service")
                .output()
                .expect("run production backend selection child with mock Secret Service");
            assert!(
                output.status.success(),
                "production Secret Service child failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(
                harness.open_session_calls() >= 4,
                "expected production KeyringSecretStore/default_secret_store to call D-Bus Secret Service directly, got {} sessions",
                harness.open_session_calls()
            );
            let remaining = harness.snapshot_items();
            assert_eq!(remaining.len(), 1);
            assert_eq!(
                remaining[0].0.get("target").map(String::as_str),
                Some("secondary")
            );
            assert_eq!(remaining[0].1, "sk-secondary-intact");
        });

        // 2. With a session bus that has NO `org.freedesktop.secrets` daemon,
        // `default_secret_store()` fails cleanly instead of silently opening a
        // separate file-backed store.
        let empty_bus = PrivateSessionBus::start();
        let output = Command::new(&current_exe)
            .args([
                "--exact",
                "secrets::oo7_tests::production_backend_selection_child_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", &empty_bus.address)
            .env(CHILD_MODE_ENV, "without_secret_service")
            .output()
            .expect("run production backend selection child without Secret Service");
        assert!(
            output.status.success(),
            "missing Secret Service child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    #[ignore = "invoked as a subprocess by oo7_production_backend_selection_uses_session_dbus_secret_service"]
    fn production_backend_selection_child_probe() {
        let Some(mode) = std::env::var(CHILD_MODE_ENV).ok() else {
            return;
        };

        match mode.as_str() {
            "with_secret_service" => {
                let store = default_secret_store().expect(
                    "default_secret_store must succeed against session D-Bus Secret Service",
                );
                let existing = store
                    .get("provider:openai")
                    .expect("read existing Secret Service credential")
                    .expect("existing D-Bus credential must be preserved");
                assert_eq!(existing.expose(), "sk-existing-dbus-account");

                let direct = KeyringSecretStore::new();
                direct
                    .set("provider:openai", &SecretKey::new("sk-rotated-via-dbus"))
                    .expect("update existing credential via KeyringSecretStore");
                assert_eq!(
                    store
                        .get("provider:openai")
                        .expect("read rotated credential")
                        .expect("rotated credential present")
                        .expose(),
                    "sk-rotated-via-dbus"
                );
                direct
                    .delete("provider:openai")
                    .expect("delete default-target credential via KeyringSecretStore");
                assert_eq!(
                    store
                        .get("provider:openai")
                        .expect("verify default-target credential deleted"),
                    None
                );
            }
            "without_secret_service" => {
                let err = default_secret_store()
                    .err()
                    .expect("missing org.freedesktop.secrets must return an error");
                assert!(
                    matches!(err, crate::StoreError::SecretStore(_)),
                    "expected StoreError::SecretStore, got {err:?}"
                );
            }
            other => panic!("unexpected {CHILD_MODE_ENV} value: {other}"),
        }
    }
}
