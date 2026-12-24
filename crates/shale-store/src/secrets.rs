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

use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, TryLockError,
};
use std::thread;
use std::time::{Duration, Instant};

use shale_core::{CoreError, CoreResult, SecretKey, SecretStore, SecretTransaction};

use crate::error::{StoreError, StoreResult};
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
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
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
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

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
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
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    fn existing_entry(&self, account: &str) -> CoreResult<Option<keyring::Entry>> {
        match self.entry(account) {
            Ok(entry) => Ok(Some(entry)),
            Err(CoreError::SecretAccountTooLong { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Runs `op` on this service's credentials, splitting long secrets where one
    /// credential cannot hold them.
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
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
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
fn map_keyring_error<T>(res: Result<T, keyring::Error>) -> CoreResult<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(keyring_error(e)),
    }
}

#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
fn keyring_error(err: keyring::Error) -> CoreError {
    match err {
        keyring::Error::TooLong(what, limit) => too_long(&what, limit),
        err => unavailable(format!("keychain error: {err}")),
    }
}

#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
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

    fn is_persistent(&self) -> bool {
        true
    }
}

/// The OS credentials of a [`KeyringSecretStore`], one per account.
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
struct KeychainEntries<'a>(&'a KeyringSecretStore);

#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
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

#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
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

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
const DEFAULT_KEYRING_TARGET: &str = "default";

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
fn keychain_error(error: impl std::fmt::Display) -> CoreError {
    unavailable(format!("keychain error: {error}"))
}

/// One connection to the D-Bus Secret Service.
///
/// Lookups never unlock or create a collection, so the startup availability
/// probe cannot open a password prompt. Only a matched item is unlocked, and
/// only [`Self::set`] unlocks or creates the default collection, when it has to
/// store a new item.
#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
struct SecretServiceClient {
    /// Kept beside `service` because `oo7` has no public service-wide search.
    connection: oo7::zbus::Connection,
    service: oo7::dbus::Service,
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
impl SecretServiceClient {
    /// Connects to the Secret Service on the session bus.
    ///
    /// This deliberately avoids `oo7::Keyring::new()`, which switches sandboxed
    /// installations (Flatpak/Snap) to a separate portal-backed file keyring and
    /// would make credentials written by earlier `keyring`-backed releases
    /// appear lost.
    ///
    /// It also avoids the 30 second reply limit of `oo7::dbus::Service::new()`.
    /// KeePassXC answers a search only after the user has unlocked the database,
    /// so with a limit a slow unlock would make saved keys look missing. The
    /// startup probe has its own limit in [`DeferredSecretStore`].
    async fn connect_session() -> CoreResult<Self> {
        let connection = oo7::zbus::connection::Builder::session()
            .build()
            .await
            .map_err(keychain_error)?;
        Self::with_connection(connection).await
    }

    async fn with_connection(connection: oo7::zbus::Connection) -> CoreResult<Self> {
        let service = oo7::dbus::Service::new_with_connection(&connection)
            .await
            .map_err(keychain_error)?;
        Ok(Self {
            connection,
            service,
        })
    }

    /// Searches every collection for `attributes` and returns the paths of all
    /// matches, locked and unlocked, without unlocking anything.
    async fn search_service(
        &self,
        attributes: &HashMap<&str, &str>,
    ) -> CoreResult<Vec<oo7::zbus::OwnedObjectPath>> {
        let reply = self
            .connection
            .call_method(
                Some("org.freedesktop.secrets"),
                "/org/freedesktop/secrets",
                Some("org.freedesktop.Secret.Service"),
                "SearchItems",
                attributes,
            )
            .await
            .map_err(keychain_error)?;
        let (mut matches, locked): (
            Vec<oo7::zbus::OwnedObjectPath>,
            Vec<oo7::zbus::OwnedObjectPath>,
        ) = reply.body().deserialize().map_err(keychain_error)?;
        matches.extend(locked);
        Ok(matches)
    }

    /// Turns a path returned by [`Self::search_service`] into an `oo7` item,
    /// which `oo7` only hands out through the owning collection.
    async fn item_at_path(
        &self,
        path: &oo7::zbus::OwnedObjectPath,
        attributes: &HashMap<&str, &str>,
    ) -> CoreResult<oo7::dbus::Item> {
        let vanished = || unavailable("keychain error: matching item is no longer available");
        let owner = self
            .service
            .collections()
            .await
            .map_err(keychain_error)?
            .into_iter()
            .find(|collection| {
                path.as_str()
                    .strip_prefix(collection.path().as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
            .ok_or_else(vanished)?;
        let find_in_owner = async || -> CoreResult<Option<oo7::dbus::Item>> {
            Ok(owner
                .search_items(attributes)
                .await
                .map_err(keychain_error)?
                .into_iter()
                .find(|item| item.path().as_str() == path.as_str()))
        };
        if let Some(item) = find_in_owner().await? {
            return Ok(item);
        }
        // Some services hide the items of a locked collection from a search
        // inside that collection. A match exists, so unlocking is justified.
        owner.unlock(None).await.map_err(keychain_error)?;
        find_in_owner().await?.ok_or_else(vanished)
    }

    /// Finds the single item for `(service, account)`, following `keyring`
    /// 3.6.3 so that credentials written by earlier releases stay reachable.
    async fn resolve_item(
        &self,
        service: &str,
        account: &str,
    ) -> CoreResult<Option<oo7::dbus::Item>> {
        // Primary lookup: exact `(service, username, target = "default")` in
        // every collection. The target names no collection here: an item stays
        // where it was created when the user later changes the default one.
        // Items stored under another target are never selected.
        let default_attrs = HashMap::from([
            ("service", service),
            ("username", account),
            ("target", DEFAULT_KEYRING_TARGET),
        ]);
        let matches = self.search_service(&default_attrs).await?;
        match matches.as_slice() {
            [] => {}
            [path] => return self.item_at_path(path, &default_attrs).await.map(Some),
            _ => {
                return Err(unavailable(format!(
                    "keychain error: ambiguous credential match ({} items for service '{service}', account '{account}', target '{DEFAULT_KEYRING_TARGET}')",
                    matches.len()
                )));
            }
        }

        // Legacy fallback: an unambiguous targetless item (`keyring` v1 or a
        // third-party tool). Those were only ever looked up in the default
        // collection, which may not exist yet.
        let Some(default_collection) = self
            .service
            .with_alias(oo7::dbus::Service::DEFAULT_COLLECTION)
            .await
            .map_err(keychain_error)?
        else {
            return Ok(None);
        };
        let legacy_attrs = HashMap::from([("service", service), ("username", account)]);
        let candidates = default_collection
            .search_items(&legacy_attrs)
            .await
            .map_err(keychain_error)?;
        let mut targetless = Vec::new();
        for item in candidates {
            // A locked item may not report its real attributes, which would make
            // an item with another target look targetless. Unlock it before the
            // first property read, because the proxy caches properties.
            item.unlock(None).await.map_err(keychain_error)?;
            let attrs = item.attributes().await.map_err(keychain_error)?;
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

    async fn get(&self, service: &str, account: &str) -> CoreResult<Option<SecretKey>> {
        let Some(item) = self.resolve_item(service, account).await? else {
            return Ok(None);
        };
        item.unlock(None).await.map_err(keychain_error)?;
        let secret = item.secret().await.map_err(keychain_error)?;
        let text = secret
            .as_str()
            .ok_or_else(|| unavailable("keychain error: stored secret is not valid UTF-8"))?;
        Ok(Some(SecretKey::new(text.to_owned())))
    }

    async fn set(&self, service: &str, account: &str, secret: &SecretKey) -> CoreResult<()> {
        if let Some(item) = self.resolve_item(service, account).await? {
            return Self::overwrite(&item, secret).await;
        }

        // A new item is needed. This is the only place that may create the
        // default collection or unlock it without a matching item.
        let collection = match self.service.default_collection().await {
            Ok(collection) => collection,
            // Only creating the collection can prompt here, not looking it up.
            // GNOME Keyring also answers this when it cannot show a prompt.
            Err(oo7::dbus::Error::Dismissed) => {
                return Err(CoreError::SecretStorageDeclined(
                    "there is no default keyring, and the prompt to create one was dismissed"
                        .to_owned(),
                ));
            }
            Err(error) => return Err(keychain_error(error)),
        };
        if collection.is_locked().await.map_err(keychain_error)? {
            collection.unlock(None).await.map_err(keychain_error)?;
            // Unlocking can reveal a targetless item that the service hid while
            // the collection was locked. Update it instead of adding a second.
            if let Some(item) = self.resolve_item(service, account).await? {
                return Self::overwrite(&item, secret).await;
            }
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
            .map_err(keychain_error)?;
        Ok(())
    }

    /// Returns `true` if [`Self::set`] can add an item without any prompt, which
    /// needs a default collection that is already unlocked.
    async fn default_collection_is_unlocked(&self) -> CoreResult<bool> {
        let default_collection = self
            .service
            .with_alias(oo7::dbus::Service::DEFAULT_COLLECTION)
            .await
            .map_err(keychain_error)?;
        match default_collection {
            Some(collection) => Ok(!collection.is_locked().await.map_err(keychain_error)?),
            None => Ok(false),
        }
    }

    async fn overwrite(item: &oo7::dbus::Item, secret: &SecretKey) -> CoreResult<()> {
        item.unlock(None).await.map_err(keychain_error)?;
        item.set_secret(oo7::Secret::text(secret.expose()))
            .await
            .map_err(keychain_error)
    }

    async fn delete(&self, service: &str, account: &str) -> CoreResult<()> {
        let Some(item) = self.resolve_item(service, account).await? else {
            return Ok(());
        };
        item.unlock(None).await.map_err(keychain_error)?;
        item.delete(None).await.map_err(keychain_error)
    }
}

#[cfg(all(
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
impl SecretStore for KeyringSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        futures::executor::block_on(async {
            let client = SecretServiceClient::connect_session().await?;
            client.get(&self.service, account).await
        })
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        futures::executor::block_on(async {
            let client = SecretServiceClient::connect_session().await?;
            client.set(&self.service, account, secret).await
        })
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        futures::executor::block_on(async {
            let client = SecretServiceClient::connect_session().await?;
            client.delete(&self.service, account).await
        })
    }

    /// There is a place to keep secrets only while a Secret Service answers.
    fn is_persistent(&self) -> bool {
        futures::executor::block_on(SecretServiceClient::connect_session()).is_ok()
    }

    fn stores_new_secrets_without_prompt(&self) -> bool {
        futures::executor::block_on(async {
            let client = SecretServiceClient::connect_session().await?;
            client.default_collection_is_unlocked().await
        })
        .unwrap_or_else(|err: CoreError| {
            tracing::warn!(error = %err, "could not look up the default keyring");
            false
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
    /// While the keychain is in use this holds only changes that it rejected in an
    /// upgrade, and secrets that the user declined to create a keyring for.
    session_changes: Mutex<HashMap<String, Option<SecretKey>>>,
    /// Accounts in `session_changes` whose secret stayed in memory because the user
    /// declined to create a keyring. Other changes that the keychain rejected are
    /// not listed: writing those again could open another prompt.
    declined_accounts: Mutex<HashSet<String>>,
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
            declined_accounts: Mutex::new(HashSet::new()),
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

    /// Keeps `secret` in memory because the user declined to create a keyring.
    fn keep_declined(&self, account: &str, secret: &SecretKey) {
        lock_ignoring_poison(&self.session_changes)
            .insert(account.to_owned(), Some(secret.clone()));
        lock_ignoring_poison(&self.declined_accounts).insert(account.to_owned());
    }

    /// Drops the recorded change of `account`: the keychain is authoritative again.
    fn forget_session_change(&self, account: &str) {
        lock_ignoring_poison(&self.session_changes).remove(account);
        lock_ignoring_poison(&self.declined_accounts).remove(account);
    }

    /// Writes a declined secret, unless the keychain has an entry for `account` by now.
    /// It had none when the user declined, so that entry is newer: another Shale
    /// process stored it.
    fn store_declined(
        keychain: &dyn SecretStore,
        account: &str,
        secret: &SecretKey,
    ) -> CoreResult<()> {
        if keychain.get(account)?.is_some() {
            tracing::info!(
                account,
                "keeping the newer keychain entry instead of a session credential"
            );
            return Ok(());
        }
        keychain.set(account, secret)
    }

    /// Writes secrets that the user declined to create a keyring for, if there is one
    /// by now, and returns the accounts that were saved. It never opens a prompt.
    ///
    /// The caller must hold `mutation_gate` exclusively, so that a newer value saved
    /// at the same time is not overwritten.
    fn save_declined_secrets(&self, keychain: &dyn SecretStore) -> Vec<String> {
        let mut declined: Vec<(String, SecretKey)> = {
            let accounts = lock_ignoring_poison(&self.declined_accounts).clone();
            let changes = lock_ignoring_poison(&self.session_changes);
            accounts
                .into_iter()
                .filter_map(|account| {
                    let secret = changes.get(&account)?.clone()?;
                    Some((account, secret))
                })
                .collect()
        };
        if declined.is_empty() || !keychain.stores_new_secrets_without_prompt() {
            return Vec::new();
        }
        declined.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut saved = Vec::new();
        for (account, secret) in declined {
            match Self::store_declined(keychain, &account, &secret) {
                Ok(()) => {
                    self.forget_session_change(&account);
                    saved.push(account);
                }
                // The keyring is gone again. Do not ask for every other secret.
                Err(CoreError::SecretStorageDeclined(_)) => break,
                Err(err) => tracing::warn!(
                    account = %account,
                    error = %err,
                    "failed to move a session credential to the new keyring"
                ),
            }
        }
        saved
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
                    if matches!(err, CoreError::SecretStorageDeclined(_)) {
                        lock_ignoring_poison(&self.declined_accounts).insert(account.clone());
                    }
                    if change.is_some() {
                        unsaved_accounts.push(account);
                    } else {
                        unremoved_accounts.push(account);
                    }
                }
            }
        }
        unremoved_accounts.sort();

        // Switch backends before dropping the replayed changes: `get` looks at the
        // changes first, so every key stays readable throughout.
        self.resolve(Some(Arc::clone(&keychain)), SecretBackendStatus::Keychain);
        for account in &applied {
            self.forget_session_change(account);
        }
        // The user may have declined a keyring for one secret and agreed for a later one.
        let saved_after_all = self.save_declined_secrets(&*keychain);
        saved_keys += saved_after_all.len();
        unsaved_accounts.retain(|account| !saved_after_all.contains(account));
        unsaved_accounts.sort();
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
        let result = self.apply_change_to_backend(account, change);
        self.save_declined_secrets_if_idle();
        result
    }

    /// Saves secrets that were declined earlier if this change led to a keyring.
    fn save_declined_secrets_if_idle(&self) {
        if lock_ignoring_poison(&self.inner.declined_accounts).is_empty() {
            return;
        }
        // Do not wait: another change can hold the gate for as long as its prompt is
        // open. That change comes here itself when it is done.
        let _exclusive = match self.inner.mutation_gate.try_write() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if let Some(keychain) = self.inner.keychain() {
            self.inner.save_declined_secrets(&*keychain);
        }
    }

    fn apply_change_to_backend(&self, account: &str, change: Option<&SecretKey>) -> CoreResult<()> {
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
            Some(secret) => match keychain.set(account, secret) {
                // The keychain has no entry for this account, so keeping the secret
                // in memory hides nothing. Other accounts still use the keychain.
                Err(CoreError::SecretStorageDeclined(reason)) => {
                    tracing::warn!(
                        account,
                        reason,
                        "keeping a credential for this session only"
                    );
                    self.inner.keep_declined(account, secret);
                    return Ok(());
                }
                result => result?,
            },
            None => keychain.delete(account)?,
        }
        // The keychain is now authoritative for an account it rejected earlier.
        self.inner.forget_session_change(account);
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

    fn is_persistent(&self) -> bool {
        self.wait_status().is_persistent()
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
        let declined = lock_ignoring_poison(&self.inner.declined_accounts).contains(account);
        match &change {
            Some(Some(secret)) => {
                let result = if declined {
                    ProbeInner::store_declined(&*keychain, account, secret)
                } else {
                    keychain.set(account, secret)
                };
                match result {
                    // Declined again: it stays in memory, as `is_session_only` reports.
                    Err(CoreError::SecretStorageDeclined(_)) => {
                        self.inner.keep_declined(account, secret);
                        return Ok(());
                    }
                    result => result?,
                }
            }
            Some(None) => keychain.delete(account)?,
            None => return Ok(()),
        }
        self.inner.forget_session_change(account);
        self.inner.save_declined_secrets(&*keychain);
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

#[cfg(all(
    test,
    feature = "system-keyring",
    any(target_os = "linux", target_os = "freebsd")
))]
// Clippy takes only a plain `#[cfg(test)]` for a test module, not `cfg(all(test, ..))`.
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod oo7_tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use futures::channel::oneshot;
    use oo7::zbus::object_server::SignalEmitter;
    use oo7::zbus::{self, OwnedObjectPath, OwnedVariant, Variant};
    use shale_core::{CoreError, SecretKey, SecretStore};

    use super::{
        DEFAULT_KEYRING_TARGET, DeferredSecretStore, KEYCHAIN_SERVICE, KeyringSecretStore,
        SecretBackendStatus, SecretServiceClient, default_secret_store,
    };

    const SECRET_SERVICE_NAME: &str = "org.freedesktop.secrets";
    const SERVICE_PATH: &str = "/org/freedesktop/secrets";
    const SESSION_PATH: &str = "/org/freedesktop/secrets/session/s1";
    const DEFAULT_COLLECTION_PATH: &str = "/org/freedesktop/secrets/collection/default";
    const SECOND_COLLECTION_PATH: &str = "/org/freedesktop/secrets/collection/second";
    const PENDING_PROMPT_PATH: &str = "/org/freedesktop/secrets/prompt/p1";
    const DISMISSED_PROMPT_PATH: &str = "/org/freedesktop/secrets/prompt/p2";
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
        /// Every served collection and whether it is locked.
        collections: HashMap<String, bool>,
        default_alias: Option<String>,
        /// `Unlock` of a locked object returns a prompt that is never completed,
        /// like a password dialog that nobody answers.
        unlock_waits_for_user: bool,
        /// `Unlock` of a locked object and `CreateCollection` return a prompt that
        /// the user cancels.
        user_dismisses_prompts: bool,
        /// Every `SearchItems` call fails.
        search_fails: bool,
        /// The next `SearchItems` call replies only after `AnswerSearch`, like
        /// KeePassXC, which first waits for the user to unlock the database.
        search_gate: Option<oneshot::Receiver<()>>,
        answer_search: Option<oneshot::Sender<()>>,
        /// Collection searches leave out locked items instead of returning them.
        hide_locked_items: bool,
        /// Locked items report no attributes when read directly.
        withhold_locked_attributes: bool,
        open_session_calls: usize,
        unlock_calls: usize,
        create_collection_calls: usize,
        items: Vec<StoredItem>,
    }

    impl SecretServiceState {
        fn is_locked(&self, item: &StoredItem) -> bool {
            item.locked
                || self
                    .collections
                    .iter()
                    .any(|(path, locked)| *locked && in_collection(&item.path, path))
        }

        fn is_locked_path(&self, path: &OwnedObjectPath) -> bool {
            self.collections
                .get(path.as_str())
                .copied()
                .unwrap_or(false)
                || self
                    .items
                    .iter()
                    .any(|item| item.path == *path && self.is_locked(item))
        }

        /// Paths of matching items under `collection`, split as unlocked and locked.
        fn search(
            &self,
            collection: Option<&str>,
            attributes: &HashMap<String, String>,
        ) -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
            let (locked, unlocked): (Vec<_>, Vec<_>) = self
                .items
                .iter()
                .filter(|item| collection.is_none_or(|path| in_collection(&item.path, path)))
                .filter(|item| {
                    attributes
                        .iter()
                        .all(|(k, v)| item.attributes.get(k) == Some(v))
                })
                .partition(|item| self.is_locked(item));
            let paths = |items: Vec<&StoredItem>| items.iter().map(|i| i.path.clone()).collect();
            (paths(unlocked), paths(locked))
        }
    }

    fn in_collection(item: &OwnedObjectPath, collection: &str) -> bool {
        item.as_str()
            .strip_prefix(collection)
            .is_some_and(|rest| rest.starts_with('/'))
    }

    fn object_path(path: &str) -> Result<OwnedObjectPath, zbus::fdo::Error> {
        OwnedObjectPath::try_from(path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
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
            let guard = self.state.lock().expect("lock mock secret service");
            match &guard.default_alias {
                Some(path) if name == "default" => object_path(path),
                _ => object_path(NO_PROMPT_PATH),
            }
        }

        #[zbus(property)]
        fn collections(&self) -> Vec<OwnedObjectPath> {
            let guard = self.state.lock().expect("lock mock secret service");
            guard
                .collections
                .keys()
                .map(|path| object_path(path).expect("valid collection path"))
                .collect()
        }

        async fn search_items(
            &self,
            attributes: HashMap<String, String>,
        ) -> Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>), zbus::fdo::Error> {
            let gate = self
                .state
                .lock()
                .expect("lock mock secret service")
                .search_gate
                .take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            let guard = self.state.lock().expect("lock mock secret service");
            if guard.search_fails {
                return Err(zbus::fdo::Error::Failed("keyring is broken".to_owned()));
            }
            Ok(guard.search(None, &attributes))
        }

        /// Not part of the Secret Service API: lets the waiting search reply.
        fn answer_search(&self) {
            let mut guard = self.state.lock().expect("lock mock secret service");
            if let Some(answer) = guard.answer_search.take() {
                let _ = answer.send(());
            }
        }

        /// Not part of the Secret Service API: the user agrees from now on.
        fn accept_prompts(&self) {
            self.state
                .lock()
                .expect("lock mock secret service")
                .user_dismisses_prompts = false;
        }

        async fn create_collection(
            &self,
            #[zbus(object_server)] server: &zbus::ObjectServer,
            _properties: HashMap<String, OwnedVariant>,
            alias: String,
        ) -> Result<(OwnedObjectPath, OwnedObjectPath), zbus::fdo::Error> {
            {
                let mut guard = self.state.lock().expect("lock mock secret service");
                guard.create_collection_calls += 1;
                if guard.user_dismisses_prompts {
                    return Ok((
                        object_path(NO_PROMPT_PATH)?,
                        object_path(DISMISSED_PROMPT_PATH)?,
                    ));
                }
                guard
                    .collections
                    .insert(DEFAULT_COLLECTION_PATH.to_owned(), false);
                if alias == "default" {
                    guard.default_alias = Some(DEFAULT_COLLECTION_PATH.to_owned());
                }
            }
            server
                .at(
                    DEFAULT_COLLECTION_PATH,
                    MockCollection {
                        path: DEFAULT_COLLECTION_PATH,
                        state: Arc::clone(&self.state),
                    },
                )
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            Ok((
                object_path(DEFAULT_COLLECTION_PATH)?,
                object_path(NO_PROMPT_PATH)?,
            ))
        }

        fn unlock(
            &self,
            objects: Vec<OwnedObjectPath>,
        ) -> Result<(Vec<OwnedObjectPath>, OwnedObjectPath), zbus::fdo::Error> {
            let mut guard = self.state.lock().expect("lock mock secret service");
            guard.unlock_calls += 1;
            // A real service returns unlocked objects at once and only asks the user
            // about locked ones.
            let (locked, unlocked): (Vec<_>, Vec<_>) = objects
                .iter()
                .cloned()
                .partition(|path| guard.is_locked_path(path));
            if !locked.is_empty() && guard.unlock_waits_for_user {
                return Ok((unlocked, object_path(PENDING_PROMPT_PATH)?));
            }
            if !locked.is_empty() && guard.user_dismisses_prompts {
                return Ok((unlocked, object_path(DISMISSED_PROMPT_PATH)?));
            }
            for path in &objects {
                // Unlocking an item unlocks its collection, as GNOME Keyring does.
                for (collection, locked) in &mut guard.collections {
                    if path.as_str() == collection || in_collection(path, collection) {
                        *locked = false;
                    }
                }
                for item in &mut guard.items {
                    if item.path == *path {
                        item.locked = false;
                    }
                }
            }
            Ok((objects, object_path(NO_PROMPT_PATH)?))
        }
    }

    /// A prompt that is shown but never sends `Completed`.
    struct PendingPrompt;

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Prompt", crate = "oo7::zbus")]
    impl PendingPrompt {
        fn prompt(&self, _window_id: String) {}
    }

    /// A prompt that the user cancels as soon as it is shown.
    struct DismissedPrompt;

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Prompt", crate = "oo7::zbus")]
    impl DismissedPrompt {
        async fn prompt(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
            _window_id: String,
        ) -> Result<(), zbus::fdo::Error> {
            Self::completed(&emitter, true, Variant::from(""))
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }

        #[zbus(signal)]
        async fn completed(
            emitter: &SignalEmitter<'_>,
            dismissed: bool,
            result: Variant<'_>,
        ) -> zbus::Result<()>;
    }

    struct MockSession;

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Session", crate = "oo7::zbus")]
    impl MockSession {
        fn close(&self) {}
    }

    struct MockCollection {
        path: &'static str,
        state: SharedState,
    }

    #[oo7::zbus::interface(name = "org.freedesktop.Secret.Collection", crate = "oo7::zbus")]
    impl MockCollection {
        #[zbus(property)]
        fn locked(&self) -> bool {
            self.state
                .lock()
                .expect("lock mock secret service")
                .collections[self.path]
        }

        fn search_items(&self, attributes: HashMap<String, String>) -> Vec<OwnedObjectPath> {
            let guard = self.state.lock().expect("lock mock secret service");
            let (mut found, locked) = guard.search(Some(self.path), &attributes);
            if !guard.hide_locked_items {
                found.extend(locked);
            }
            found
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
                if guard.collections[self.path] {
                    return Err(zbus::fdo::Error::Failed("collection is locked".to_owned()));
                }
                if replace
                    && let Some(existing) = guard.items.iter_mut().find(|item| {
                        in_collection(&item.path, self.path) && item.attributes == attributes
                    })
                {
                    existing.label = label;
                    existing.secret = secret.2;
                    existing.content_type = secret.3;
                    existing.locked = false;
                    (existing.path.clone(), false)
                } else {
                    guard.next_id += 1;
                    let path =
                        OwnedObjectPath::try_from(format!("{}/item_{}", self.path, guard.next_id))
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
                .filter(|item| !(guard.withhold_locked_attributes && guard.is_locked(item)))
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
                .is_some_and(|item| guard.is_locked(item))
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
            if guard.is_locked(item) {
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
            let index = guard
                .items
                .iter()
                .position(|item| item.path == self.path)
                .ok_or_else(|| zbus::fdo::Error::UnknownObject("item deleted".to_owned()))?;
            if guard.is_locked(&guard.items[index]) {
                return Err(zbus::fdo::Error::Failed("item is locked".to_owned()));
            }
            let item = &mut guard.items[index];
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
                if guard
                    .items
                    .iter()
                    .any(|item| item.path == self.path && guard.is_locked(item))
                {
                    return Err(zbus::fdo::Error::Failed("item is locked".to_owned()));
                }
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
        /// Starts the service with one locked collection that is the default.
        async fn start() -> Self {
            Self::start_with(SecretServiceState {
                collections: HashMap::from([(DEFAULT_COLLECTION_PATH.to_owned(), true)]),
                default_alias: Some(DEFAULT_COLLECTION_PATH.to_owned()),
                ..SecretServiceState::default()
            })
            .await
        }

        async fn start_with(state: SecretServiceState) -> Self {
            let bus = PrivateSessionBus::start();
            let paths: Vec<&'static str> = [DEFAULT_COLLECTION_PATH, SECOND_COLLECTION_PATH]
                .into_iter()
                .filter(|path| state.collections.contains_key(*path))
                .collect();
            let state = Arc::new(Mutex::new(state));
            let mut builder = zbus::connection::Builder::address(bus.address.as_str())
                .name(SECRET_SERVICE_NAME)
                .serve_at(
                    SERVICE_PATH,
                    MockService {
                        state: Arc::clone(&state),
                    },
                )
                .serve_at(SESSION_PATH, MockSession)
                .serve_at(PENDING_PROMPT_PATH, PendingPrompt)
                .serve_at(DISMISSED_PROMPT_PATH, DismissedPrompt);
            for path in paths {
                builder = builder.serve_at(
                    path,
                    MockCollection {
                        path,
                        state: Arc::clone(&state),
                    },
                );
            }
            let server_conn = builder
                .build()
                .await
                .expect("start mock org.freedesktop.secrets service");
            Self {
                bus,
                server_conn,
                state,
            }
        }

        async fn open_client(&self) -> SecretServiceClient {
            let connection = zbus::connection::Builder::address(self.bus.address.as_str())
                .build()
                .await
                .expect("connect test client to private D-Bus session");
            SecretServiceClient::with_connection(connection)
                .await
                .expect("open oo7 D-Bus Secret Service")
        }

        async fn seed_item(&self, label: &str, attrs: &[(&str, &str)], secret: &str, locked: bool) {
            self.seed_item_in(DEFAULT_COLLECTION_PATH, label, attrs, secret, locked)
                .await;
        }

        async fn seed_item_in(
            &self,
            collection: &str,
            label: &str,
            attrs: &[(&str, &str)],
            secret: &str,
            locked: bool,
        ) {
            let path = {
                let mut guard = self.state.lock().expect("lock mock secret service");
                guard.next_id += 1;
                let path =
                    OwnedObjectPath::try_from(format!("{collection}/item_{}", guard.next_id))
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

        /// Runs `read` on the current service state.
        fn inspect<T>(&self, read: impl FnOnce(&mut SecretServiceState) -> T) -> T {
            read(&mut self.state.lock().expect("lock mock secret service"))
        }

        fn run_child(&self, mode: &str) {
            run_child_on_bus(&self.bus.address, mode);
        }
    }

    #[test]
    fn oo7_roundtrip_updates_legacy_keyring_items_and_deletes_cleanly() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            let client = harness.open_client().await;

            // Absent entry returns Ok(None), deleting absent entry is a no-op.
            assert_eq!(
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            client
                .delete(KEYCHAIN_SERVICE, "provider:openai")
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

            let loaded = client
                .get(KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap()
                .expect("legacy item must remain readable");
            assert_eq!(loaded.expose(), "sk-legacy-123");

            // Updating must overwrite in place rather than leaving a stale duplicate.
            client
                .set(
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
            let updated = client
                .get(KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap()
                .expect("updated item must exist");
            assert_eq!(updated.expose(), "sk-updated-456");

            // Creating a brand-new item works and isolates by account name.
            client
                .set(
                    KEYCHAIN_SERVICE,
                    "provider:anthropic",
                    &SecretKey::new("sk-ant-789"),
                )
                .await
                .unwrap();
            assert_eq!(
                client
                    .get(KEYCHAIN_SERVICE, "provider:anthropic")
                    .await
                    .unwrap()
                    .expect("anthropic item")
                    .expose(),
                "sk-ant-789"
            );

            // Deleting one account leaves others intact.
            client
                .delete(KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            assert_eq!(
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                client
                    .get(KEYCHAIN_SERVICE, "provider:anthropic")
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
            let client = harness.open_client().await;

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
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap()
                    .expect("default target must be selected")
                    .expose(),
                "sk-default-v1"
            );

            // Updating the default entry leaves the second target untouched.
            client
                .set(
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
            client
                .delete(KEYCHAIN_SERVICE, "provider:openai")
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
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            client
                .delete(KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            assert_eq!(harness.snapshot_items().len(), 1);

            client
                .set(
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
            let client = harness.open_client().await;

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
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap()
                    .expect("unambiguous targetless legacy item must be readable")
                    .expose(),
                "sk-legacy-targetless-v1"
            );

            client
                .set(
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
            client
                .delete(KEYCHAIN_SERVICE, "provider:openai")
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
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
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
            let default_client = default_harness.open_client().await;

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
                default_client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("ambiguous default get must fail"),
                default_client
                    .set(
                        KEYCHAIN_SERVICE,
                        "provider:openai",
                        &SecretKey::new("sk-should-not-write"),
                    )
                    .await
                    .expect_err("ambiguous default set must fail"),
                default_client
                    .delete(KEYCHAIN_SERVICE, "provider:openai")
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
            let legacy_client = legacy_harness.open_client().await;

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
                legacy_client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("ambiguous legacy get must fail"),
                legacy_client
                    .set(
                        KEYCHAIN_SERVICE,
                        "provider:openai",
                        &SecretKey::new("sk-should-not-write"),
                    )
                    .await
                    .expect_err("ambiguous legacy set must fail"),
                legacy_client
                    .delete(KEYCHAIN_SERVICE, "provider:openai")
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

            harness.run_child("with_secret_service");
            assert!(
                harness.inspect(|state| state.open_session_calls) >= 4,
                "expected production KeyringSecretStore/default_secret_store to call D-Bus Secret Service directly, got {} sessions",
                harness.inspect(|state| state.open_session_calls)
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
        run_child_on_bus(&empty_bus.address, "without_secret_service");
    }

    /// Attributes that `keyring` 3.6.3 wrote for an account.
    fn keyring_v3_attributes(account: &str) -> [(&str, &str); 4] {
        [
            ("service", KEYCHAIN_SERVICE),
            ("username", account),
            ("target", DEFAULT_KEYRING_TARGET),
            ("application", "rust-keyring"),
        ]
    }

    /// Two collections: the default one, and an unlocked or locked older one that
    /// used to be the default when its items were written.
    fn state_after_alias_switch(older_collection_locked: bool) -> SecretServiceState {
        SecretServiceState {
            collections: HashMap::from([
                (DEFAULT_COLLECTION_PATH.to_owned(), false),
                (SECOND_COLLECTION_PATH.to_owned(), older_collection_locked),
            ]),
            default_alias: Some(DEFAULT_COLLECTION_PATH.to_owned()),
            ..SecretServiceState::default()
        }
    }

    #[test]
    fn oo7_finds_items_left_in_a_former_default_collection() {
        futures::executor::block_on(async {
            for (locked, hide_locked_items) in [(false, false), (true, false), (true, true)] {
                let harness = MockSecretServiceHarness::start_with(SecretServiceState {
                    hide_locked_items,
                    ..state_after_alias_switch(locked)
                })
                .await;
                harness
                    .seed_item_in(
                        SECOND_COLLECTION_PATH,
                        "Saved before the alias moved",
                        &keyring_v3_attributes("provider:openai"),
                        "sk-former-default",
                        false,
                    )
                    .await;
                let client = harness.open_client().await;

                let loaded = client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap()
                    .expect("item in the former default collection must be found");
                assert_eq!(loaded.expose(), "sk-former-default");

                client
                    .set(
                        KEYCHAIN_SERVICE,
                        "provider:openai",
                        &SecretKey::new("sk-rotated"),
                    )
                    .await
                    .unwrap();
                let items = harness.snapshot_items();
                assert_eq!(items.len(), 1, "set must not add a second copy");
                assert_eq!(items[0].1, "sk-rotated");

                client
                    .delete(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap();
                assert!(
                    harness.snapshot_items().is_empty(),
                    "delete must remove the item it reports as deleted"
                );
            }
        });
    }

    #[test]
    fn oo7_counts_locked_and_unlocked_matches_in_all_collections_as_ambiguous() {
        futures::executor::block_on(async {
            let harness =
                MockSecretServiceHarness::start_with(state_after_alias_switch(true)).await;
            for (collection, secret) in [
                (DEFAULT_COLLECTION_PATH, "sk-unlocked"),
                (SECOND_COLLECTION_PATH, "sk-locked"),
            ] {
                harness
                    .seed_item_in(
                        collection,
                        "Copy",
                        &keyring_v3_attributes("provider:openai"),
                        secret,
                        false,
                    )
                    .await;
            }
            let client = harness.open_client().await;
            for err in [
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("get must not pick one of two copies"),
                client
                    .set(
                        KEYCHAIN_SERVICE,
                        "provider:openai",
                        &SecretKey::new("sk-should-not-write"),
                    )
                    .await
                    .expect_err("set must not pick one of two copies"),
                client
                    .delete(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .expect_err("delete must not pick one of two copies"),
            ] {
                assert!(err.to_string().contains("ambiguous"), "got {err:?}");
            }
            let secrets: Vec<String> = harness.snapshot_items().into_iter().map(|i| i.1).collect();
            assert_eq!(secrets, ["sk-unlocked", "sk-locked"]);
            assert_eq!(harness.inspect(|state| state.unlock_calls), 0);
        });
    }

    #[test]
    fn oo7_startup_probe_does_not_unlock_a_locked_keyring() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            harness.inspect(|state| state.unlock_waits_for_user = true);
            harness
                .seed_item(
                    "Existing keyring v3 item",
                    &keyring_v3_attributes("provider:openai"),
                    "sk-behind-the-lock",
                    false,
                )
                .await;
            harness.run_child("locked_keyring");
            assert_eq!(harness.inspect(|state| state.unlock_calls), 0);
            assert_eq!(harness.snapshot_items().len(), 1);
        });
    }

    #[test]
    fn oo7_creates_the_default_collection_only_to_store_a_new_item() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start_with(SecretServiceState::default()).await;
            harness.run_child("locked_keyring");
            assert_eq!(harness.inspect(|state| state.create_collection_calls), 0);

            let client = harness.open_client().await;
            client
                .set(
                    KEYCHAIN_SERVICE,
                    "provider:openai",
                    &SecretKey::new("sk-first"),
                )
                .await
                .unwrap();
            assert_eq!(harness.inspect(|state| state.create_collection_calls), 1);
            assert_eq!(
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap()
                    .expect("item in the new collection")
                    .expose(),
                "sk-first"
            );
        });
    }

    #[test]
    fn oo7_set_updates_a_targetless_item_hidden_by_the_lock() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            harness.inspect(|state| state.hide_locked_items = true);
            harness
                .seed_item(
                    "Legacy targetless item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                    ],
                    "sk-legacy",
                    false,
                )
                .await;
            harness
                .open_client()
                .await
                .set(
                    KEYCHAIN_SERVICE,
                    "provider:openai",
                    &SecretKey::new("sk-rotated"),
                )
                .await
                .unwrap();
            let items = harness.snapshot_items();
            assert_eq!(items.len(), 1, "set must not add a second copy");
            assert_eq!(items[0].1, "sk-rotated");
        });
    }

    #[test]
    fn oo7_locked_item_with_another_target_is_not_taken_for_a_targetless_one() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            harness.inspect(|state| state.withhold_locked_attributes = true);
            harness
                .seed_item(
                    "Staging item",
                    &[
                        ("service", KEYCHAIN_SERVICE),
                        ("username", "provider:openai"),
                        ("target", "staging"),
                    ],
                    "sk-staging",
                    false,
                )
                .await;
            let client = harness.open_client().await;
            assert_eq!(
                client
                    .get(KEYCHAIN_SERVICE, "provider:openai")
                    .await
                    .unwrap(),
                None
            );
            client
                .delete(KEYCHAIN_SERVICE, "provider:openai")
                .await
                .unwrap();
            assert_eq!(harness.snapshot_items()[0].1, "sk-staging");
        });
    }

    fn assert_unavailable_without_secret<T: std::fmt::Debug>(
        result: Result<T, CoreError>,
        secret: &str,
    ) {
        let err = result.expect_err("the failure must be reported");
        assert!(
            matches!(err, CoreError::SecretStoreUnavailable(_)),
            "expected an unavailable error, got {err:?}"
        );
        assert!(!format!("{err} {err:?}").contains(secret));
    }

    #[test]
    fn oo7_dismissed_unlock_is_an_error_and_changes_nothing() {
        futures::executor::block_on(async {
            let harness = MockSecretServiceHarness::start().await;
            harness.inspect(|state| state.user_dismisses_prompts = true);
            harness
                .seed_item(
                    "Existing keyring v3 item",
                    &keyring_v3_attributes("provider:openai"),
                    "sk-behind-the-lock",
                    false,
                )
                .await;
            let before = harness.snapshot_items();
            let client = harness.open_client().await;
            let typed = SecretKey::new("sk-typed");

            assert_unavailable_without_secret(
                client.get(KEYCHAIN_SERVICE, "provider:openai").await,
                "sk-behind-the-lock",
            );
            assert_unavailable_without_secret(
                client
                    .set(KEYCHAIN_SERVICE, "provider:openai", &typed)
                    .await,
                typed.expose(),
            );
            assert_unavailable_without_secret(
                client.delete(KEYCHAIN_SERVICE, "provider:openai").await,
                "sk-behind-the-lock",
            );
            // A new item needs the locked default collection. That one exists, so
            // this is a refused unlock and not a refusal to create a keyring.
            assert_unavailable_without_secret(
                client
                    .set(KEYCHAIN_SERVICE, "provider:anthropic", &typed)
                    .await,
                typed.expose(),
            );

            assert_eq!(harness.inspect(|state| state.unlock_calls), 4);
            assert_eq!(harness.snapshot_items(), before);
        });
    }

    #[test]
    fn oo7_declining_to_create_a_keyring_keeps_the_new_key_for_the_session() {
        futures::executor::block_on(async {
            // An older collection still holds a key, but no collection is the default.
            let harness = MockSecretServiceHarness::start_with(SecretServiceState {
                default_alias: None,
                user_dismisses_prompts: true,
                ..state_after_alias_switch(false)
            })
            .await;
            harness
                .seed_item_in(
                    SECOND_COLLECTION_PATH,
                    "Saved before the alias was removed",
                    &keyring_v3_attributes("provider:openai"),
                    "sk-saved",
                    false,
                )
                .await;
            harness.run_child("declined_keyring");
            // Declined twice, then accepted once. The declined key needs no prompt.
            assert_eq!(harness.inspect(|state| state.create_collection_calls), 3);
            let secrets: Vec<String> = harness
                .snapshot_items()
                .into_iter()
                .map(|(_, secret)| secret)
                .collect();
            assert_eq!(secrets, ["sk-saved", "sk-second", "sk-typed"]);
        });
    }

    #[test]
    fn oo7_slow_unlock_during_a_search_saves_keys_entered_meanwhile() {
        futures::executor::block_on(async {
            let (answer_search, search_gate) = oneshot::channel();
            let harness = MockSecretServiceHarness::start_with(SecretServiceState {
                search_gate: Some(search_gate),
                answer_search: Some(answer_search),
                ..state_after_alias_switch(false)
            })
            .await;
            harness.run_child("slow_search");
            let items = harness.snapshot_items();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].1, "sk-typed-while-waiting");
        });
    }

    /// The Linux counterpart of
    /// `platform_failures_are_unavailable_errors_that_never_echo_the_secret` in
    /// `tests/keyring_secret_store_533.rs`.
    #[test]
    fn oo7_service_failures_are_errors_that_never_echo_the_secret() {
        futures::executor::block_on(async {
            let harness =
                MockSecretServiceHarness::start_with(state_after_alias_switch(false)).await;
            let client = harness.open_client().await;
            let secret = SecretKey::new("sk-never-echoed");
            client.set(KEYCHAIN_SERVICE, "key", &secret).await.unwrap();

            harness.inspect(|state| state.search_fails = true);
            assert_unavailable_without_secret(
                client.get(KEYCHAIN_SERVICE, "key").await,
                secret.expose(),
            );
            assert_unavailable_without_secret(
                client.set(KEYCHAIN_SERVICE, "key", &secret).await,
                secret.expose(),
            );
            assert_unavailable_without_secret(
                client.delete(KEYCHAIN_SERVICE, "key").await,
                secret.expose(),
            );

            harness.inspect(|state| state.search_fails = false);
            assert_eq!(
                client.get(KEYCHAIN_SERVICE, "key").await.unwrap(),
                Some(secret),
                "failed calls must not change the entry"
            );
        });
    }

    #[test]
    fn oo7_undecodable_entry_is_an_error_that_never_echoes_its_bytes() {
        futures::executor::block_on(async {
            let harness =
                MockSecretServiceHarness::start_with(state_after_alias_switch(false)).await;
            harness
                .seed_item(
                    "Undecodable item",
                    &keyring_v3_attributes("key"),
                    "sk-never-echoed",
                    false,
                )
                .await;
            harness.inspect(|state| state.items[0].secret.push(0xff));
            assert_unavailable_without_secret(
                harness
                    .open_client()
                    .await
                    .get(KEYCHAIN_SERVICE, "key")
                    .await,
                "sk-never-echoed",
            );
        });
    }

    /// Runs [`production_backend_selection_child_probe`] in `mode` in a child
    /// process, because the session bus address is process-wide.
    fn run_child_on_bus(bus_address: &str, mode: &str) {
        let output = Command::new(std::env::current_exe().expect("resolve current test binary"))
            .args([
                "--exact",
                "secrets::oo7_tests::production_backend_selection_child_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", bus_address)
            .env(CHILD_MODE_ENV, mode)
            .output()
            .expect("run production backend selection child");
        assert!(
            output.status.success(),
            "child in mode {mode} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    #[ignore = "invoked as a subprocess by run_child_on_bus"]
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
            "locked_keyring" => {
                // The real startup path with its real time limit.
                let probe = DeferredSecretStore::spawn_probe();
                assert_eq!(probe.wait_status(), SecretBackendStatus::Keychain);
                assert_eq!(probe.get("provider:absent").expect("read absent key"), None);
                probe
                    .delete("provider:absent")
                    .expect("delete absent credential");
            }
            "declined_keyring" => {
                let store = DeferredSecretStore::spawn_probe();
                assert_eq!(store.wait_status(), SecretBackendStatus::Keychain);
                let read = |account: &str| {
                    store
                        .get(account)
                        .expect("read credential")
                        .map(|secret| secret.expose().to_owned())
                };
                let typed = SecretKey::new("sk-typed");
                let direct = KeyringSecretStore::new().set("provider:anthropic", &typed);
                assert!(
                    matches!(direct, Err(CoreError::SecretStorageDeclined(_))),
                    "got {direct:?}"
                );
                store
                    .set("provider:anthropic", &typed)
                    .expect("the key is kept for this session");
                assert!(store.is_session_only("provider:anthropic"));
                assert_eq!(read("provider:anthropic").as_deref(), Some("sk-typed"));
                // Keys in other collections must not disappear behind the fallback.
                assert_eq!(store.try_status(), Some(SecretBackendStatus::Keychain));
                assert_eq!(read("provider:openai").as_deref(), Some("sk-saved"));
                assert!(!store.is_session_only("provider:openai"));
                assert_eq!(
                    KeyringSecretStore::new()
                        .get("provider:anthropic")
                        .expect("read the keychain"),
                    None
                );

                // Agreeing to a keyring for another key also saves the declined one.
                let client = futures::executor::block_on(SecretServiceClient::connect_session())
                    .expect("connect to the session bus");
                futures::executor::block_on(client.connection.call_method(
                    Some(SECRET_SERVICE_NAME),
                    SERVICE_PATH,
                    Some("org.freedesktop.Secret.Service"),
                    "AcceptPrompts",
                    &(),
                ))
                .expect("agree to the next prompt");
                store
                    .set("provider:google", &SecretKey::new("sk-second"))
                    .expect("save a key in the new keyring");
                for account in ["provider:google", "provider:anthropic"] {
                    assert!(!store.is_session_only(account), "{account}");
                }
                assert_eq!(
                    KeyringSecretStore::new()
                        .get("provider:anthropic")
                        .expect("read the keychain"),
                    Some(typed)
                );
            }
            "slow_search" => {
                let client = futures::executor::block_on(SecretServiceClient::connect_session())
                    .expect("connect to the session bus");
                assert_eq!(
                    client.connection.method_timeout(),
                    None,
                    "a search can wait for the user to unlock a database"
                );

                let store =
                    DeferredSecretStore::spawn_probe_with_timeout(Duration::from_millis(50));
                let (report_tx, reports) = mpsc::channel();
                store.on_late_probe(move |report| {
                    let _ = report_tx.send(report);
                });
                assert!(store.wait_status().is_volatile());
                store
                    .set("provider:openai", &SecretKey::new("sk-typed-while-waiting"))
                    .expect("keep the key while the search waits");

                futures::executor::block_on(client.connection.call_method(
                    Some(SECRET_SERVICE_NAME),
                    SERVICE_PATH,
                    Some("org.freedesktop.Secret.Service"),
                    "AnswerSearch",
                    &(),
                ))
                .expect("unlock the database");
                let report = reports
                    .recv_timeout(Duration::from_secs(20))
                    .expect("the late answer must be used");
                assert_eq!(report.status, SecretBackendStatus::Keychain);
                assert_eq!(report.saved_keys, 1);
                assert!(report.unsaved_accounts.is_empty());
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
