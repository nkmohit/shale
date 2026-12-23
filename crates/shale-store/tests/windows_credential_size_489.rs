//! `KeyringSecretStore` against a credential store with the size limit of Windows
//! Credential Manager (Issue #489).
//!
//! `keyring`'s credential builder is process-global, so these tests live in their own
//! binary and install an in-process one: the real OS keychain is never touched.
#![cfg(feature = "system-keyring")]

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once};

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi};
use shale_core::{SecretKey, SecretStore};
use shale_store::KeyringSecretStore;

/// `CRED_MAX_CREDENTIAL_BLOB_SIZE`: 5 * 512 bytes.
const MAX_BLOB_BYTES: usize = 2560;

type Passwords = Arc<Mutex<HashMap<(String, String), String>>>;

struct LimitedBuilder(Passwords);

impl CredentialBuilderApi for LimitedBuilder {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Ok(Box::new(LimitedCredential {
            passwords: Arc::clone(&self.0),
            key: (service.to_owned(), user.to_owned()),
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct LimitedCredential {
    passwords: Passwords,
    key: (String, String),
}

impl CredentialApi for LimitedCredential {
    fn set_password(&self, password: &str) -> keyring::Result<()> {
        // The same check as `keyring::windows::WinCredential::validate_attributes`.
        if password.encode_utf16().count() * 2 > MAX_BLOB_BYTES {
            return Err(keyring::Error::TooLong(
                "password encoded as UTF-16".to_owned(),
                MAX_BLOB_BYTES as u32,
            ));
        }
        self.passwords
            .lock()
            .unwrap()
            .insert(self.key.clone(), password.to_owned());
        Ok(())
    }

    fn set_secret(&self, _secret: &[u8]) -> keyring::Result<()> {
        unimplemented!("KeyringSecretStore stores passwords")
    }

    fn get_password(&self) -> keyring::Result<String> {
        self.passwords
            .lock()
            .unwrap()
            .get(&self.key)
            .cloned()
            .ok_or(keyring::Error::NoEntry)
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        unimplemented!("KeyringSecretStore reads passwords")
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        self.passwords
            .lock()
            .unwrap()
            .remove(&self.key)
            .map(|_| ())
            .ok_or(keyring::Error::NoEntry)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn store(service: &str) -> KeyringSecretStore {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        keyring::set_default_credential_builder(Box::new(LimitedBuilder(Passwords::default())));
    });
    KeyringSecretStore::with_service(service)
}

#[cfg(windows)]
#[test]
fn four_kilobyte_secret_round_trips() {
    let store = store("round-trip");
    let secret = SecretKey::new(format!("Bearer {}", "x".repeat(4096)));
    store.set("header", &secret).unwrap();
    assert!(store.get("header").unwrap() == Some(secret));
    store.delete("header").unwrap();
    assert_eq!(store.get("header").unwrap(), None);
}

/// Other platforms have no such limit and store every secret in one entry, so there
/// the limited mock shows how a length rejection is reported.
#[cfg(not(windows))]
#[test]
fn length_rejection_is_not_reported_as_an_unavailable_store() {
    let err = store("rejection")
        .set("header", &SecretKey::new("x".repeat(4096)))
        .unwrap_err();
    assert!(
        matches!(err, shale_core::CoreError::SecretTooLong(_)),
        "{err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("2560"), "{message}");
    assert!(!message.contains("unavailable"), "{message}");
}
