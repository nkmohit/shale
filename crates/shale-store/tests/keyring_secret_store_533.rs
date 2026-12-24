//! Behavioural tests for `KeyringSecretStore`, the adapter that shipped builds
//! use for every API key and MCP credential (Issue #533).
//!
//! `keyring`'s credential builder is process-global, so these tests live in
//! their own binary. Every test calls [`backend`] first, which replaces the
//! platform store with an in-process one: the real OS keychain is never touched.
//!
//! Linux and FreeBSD do not use `keyring`. The same contract is tested there
//! against a fake Secret Service in `oo7_tests` in `src/secrets.rs`.
#![allow(clippy::expect_used, clippy::unwrap_used)]
#![cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi, CredentialPersistence};
use keyring::mock::MockCredential;
use shale_core::{CoreError, SecretKey, SecretStore};
use shale_store::{KeyringSecretStore, default_secret_store};

const SECRET: &str = "sk-keyring-secret-533";

/// Mock credentials by `(service, account)`.
type MockCredentials = HashMap<(String, String), Arc<MockCredential>>;

/// `keyring::mock` keeps a password inside one `Entry`, but `KeyringSecretStore`
/// opens a new `Entry` per call as it would against a real keychain. Sharing one
/// mock per `(service, account)` gives the mock that persistence.
#[derive(Clone, Default)]
struct SharedMockBackend {
    credentials: Arc<Mutex<MockCredentials>>,
}

impl SharedMockBackend {
    fn credential(&self, service: &str, account: &str) -> Arc<MockCredential> {
        let mut credentials = self.credentials.lock().unwrap();
        Arc::clone(
            credentials
                .entry((service.to_owned(), account.to_owned()))
                .or_default(),
        )
    }

    fn fail_next_call(&self, service: &str, account: &str) {
        self.credential(service, account)
            .set_error(keyring::Error::PlatformFailure("keychain is locked".into()));
    }
}

impl CredentialBuilderApi for SharedMockBackend {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Ok(Box::new(SharedMockCredential(
            self.credential(service, user),
        )))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::ProcessOnly
    }
}

struct SharedMockCredential(Arc<MockCredential>);

impl CredentialApi for SharedMockCredential {
    fn set_password(&self, password: &str) -> keyring::Result<()> {
        self.0.set_password(password)
    }

    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        self.0.set_secret(secret)
    }

    fn get_password(&self) -> keyring::Result<String> {
        self.0.get_password()
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.0.get_secret()
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        self.0.delete_credential()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Installs the mock on first use. Tests share it, so each uses its own service.
fn backend() -> &'static SharedMockBackend {
    static BACKEND: OnceLock<SharedMockBackend> = OnceLock::new();
    BACKEND.get_or_init(|| {
        let backend = SharedMockBackend::default();
        keyring::set_default_credential_builder(Box::new(backend.clone()));
        backend
    })
}

fn assert_unavailable_without_secret<T: std::fmt::Debug>(result: Result<T, CoreError>) {
    let err = result.expect_err("a platform failure must be reported");
    assert!(
        matches!(err, CoreError::SecretStoreUnavailable(_)),
        "expected an unavailable error, got {err:?}"
    );
    assert!(!format!("{err} {err:?}").contains(SECRET));
}

#[test]
fn missing_entries_are_absent_not_errors() {
    backend();
    let store = KeyringSecretStore::with_service("missing");
    assert_eq!(store.get("provider:openai").unwrap(), None);
    assert!(!store.has("provider:openai").unwrap());
    store
        .delete("provider:openai")
        .expect("deleting a missing entry succeeds");
}

#[test]
fn set_get_overwrite_delete_round_trip() {
    backend();
    let store = KeyringSecretStore::with_service("round-trip");
    store.set("a", &SecretKey::new(SECRET)).unwrap();
    store.set("b", &SecretKey::new("other")).unwrap();
    assert_eq!(store.get("a").unwrap().unwrap().expose(), SECRET);

    store.set("a", &SecretKey::new("rotated")).unwrap();
    assert_eq!(store.get("a").unwrap().unwrap().expose(), "rotated");

    store.delete("a").unwrap();
    assert_eq!(store.get("a").unwrap(), None);
    assert_eq!(store.get("b").unwrap().unwrap().expose(), "other");
    assert_eq!(
        KeyringSecretStore::with_service("other-service")
            .get("b")
            .unwrap(),
        None,
        "services must be isolated"
    );
}

#[test]
fn platform_failures_are_unavailable_errors_that_never_echo_the_secret() {
    let backend = backend();
    let service = "failures";
    let store = KeyringSecretStore::with_service(service);
    store.set("key", &SecretKey::new(SECRET)).unwrap();

    backend.fail_next_call(service, "key");
    assert_unavailable_without_secret(store.get("key"));
    backend.fail_next_call(service, "key");
    assert_unavailable_without_secret(store.set("key", &SecretKey::new(SECRET)));
    backend.fail_next_call(service, "key");
    assert_unavailable_without_secret(store.delete("key"));

    assert_eq!(
        store.get("key").unwrap().unwrap().expose(),
        SECRET,
        "failed calls must not change the entry"
    );
}

#[test]
fn undecodable_entry_is_an_error_that_never_echoes_its_bytes() {
    let mut bytes = SECRET.as_bytes().to_vec();
    bytes.push(0xff);
    backend()
        .credential("undecodable", "key")
        .set_secret(&bytes)
        .unwrap();
    assert_unavailable_without_secret(KeyringSecretStore::with_service("undecodable").get("key"));
}

#[test]
fn default_store_probe_accepts_an_absent_entry_and_rejects_a_platform_failure() {
    let backend = backend();
    let store = default_secret_store().expect("an absent probe entry means the keychain works");

    // The default store must use the "shale" service that existing keys live under.
    store
        .set("provider:openai", &SecretKey::new(SECRET))
        .unwrap();
    assert_eq!(
        backend
            .credential("shale", "provider:openai")
            .get_password()
            .unwrap(),
        SECRET
    );

    backend.fail_next_call("shale", "shale:availability-probe");
    assert!(
        default_secret_store().is_err(),
        "a failing keychain must be reported so callers can fall back"
    );
}
