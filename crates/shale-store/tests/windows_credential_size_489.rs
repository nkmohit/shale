//! `KeyringSecretStore` against a credential store with the size limits of Windows
//! Credential Manager (Issue #489).
//!
//! The `cfg(windows)` tests run the splitting code that ships on Windows, but against
//! this in-process store. They do not show that the real Credential Manager accepts the
//! part names and sizes, keeps them over a restart, and lists nothing after a delete.
//! Only a manual check on a Windows computer can show that.
//!
//! `keyring`'s credential builder is process-global, so these tests live in their own
//! binary and install an in-process one: the real OS keychain is never touched.
#![allow(clippy::expect_used, clippy::unwrap_used)]
#![cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi};
use shale_core::{CoreError, SecretKey, SecretStore};
use shale_store::KeyringSecretStore;

/// `CRED_MAX_CREDENTIAL_BLOB_SIZE`: 5 * 512 bytes.
const MAX_BLOB_BYTES: usize = 2560;

/// `CRED_MAX_USERNAME_LENGTH`: 256 + 1 + 256 bytes.
const MAX_ACCOUNT_BYTES: usize = 513;

/// Stands for a credential whose bytes are not UTF-16 text.
const UNDECODABLE: &str = "undecodable";

type Passwords = Arc<Mutex<HashMap<(String, String), String>>>;

struct LimitedBuilder(Passwords);

impl CredentialBuilderApi for LimitedBuilder {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        // `keyring::windows::WinCredential::new_with_target` checks this up front too.
        if user.len() > MAX_ACCOUNT_BYTES {
            return Err(keyring::Error::TooLong(
                "user".to_owned(),
                MAX_ACCOUNT_BYTES as u32,
            ));
        }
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
        let password = self.passwords.lock().unwrap().get(&self.key).cloned();
        match password {
            Some(password) if password == UNDECODABLE => {
                Err(keyring::Error::BadEncoding(password.into_bytes()))
            }
            Some(password) => Ok(password),
            None => Err(keyring::Error::NoEntry),
        }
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

/// Installs the limited store on first use. Tests share it, so each uses its own service.
fn passwords() -> &'static Passwords {
    static PASSWORDS: OnceLock<Passwords> = OnceLock::new();
    PASSWORDS.get_or_init(|| {
        let passwords = Passwords::default();
        keyring::set_default_credential_builder(Box::new(LimitedBuilder(Arc::clone(&passwords))));
        passwords
    })
}

fn store(service: &str) -> KeyringSecretStore {
    passwords();
    KeyringSecretStore::with_service(service)
}

/// Sorted names of all credentials that `service` has in the limited store.
fn stored_accounts(service: &str) -> Vec<String> {
    let passwords = passwords().lock().unwrap();
    let mut accounts: Vec<String> = passwords
        .keys()
        .filter(|(stored_service, _)| stored_service == service)
        .map(|(_, account)| account.clone())
        .collect();
    accounts.sort();
    accounts
}

#[test]
fn over_long_account_name_has_its_own_error_and_can_be_deleted() {
    let service = "long-name";
    let store = store(service);
    let longest = "n".repeat(MAX_ACCOUNT_BYTES);
    store.set(&longest, &SecretKey::new("short")).unwrap();
    assert_eq!(store.get(&longest).unwrap().unwrap().expose(), "short");
    store.delete(&longest).unwrap();

    let too_long = "n".repeat(MAX_ACCOUNT_BYTES + 1);
    let err = store
        .set(&too_long, &SecretKey::new("sk-value"))
        .unwrap_err();
    assert!(
        matches!(err, CoreError::SecretAccountTooLong { max_bytes: 513 }),
        "{err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("account name"), "{message}");
    assert!(message.contains("513"), "{message}");
    assert!(!message.contains("unavailable"), "{message}");
    assert!(!message.contains("sk-value"), "{message}");

    // No such credential can exist, so it is absent and there is nothing to delete.
    assert_eq!(store.get(&too_long).unwrap(), None);
    store.delete(&too_long).unwrap();
    assert!(stored_accounts(service).is_empty());
}

#[cfg(windows)]
#[test]
fn four_kilobyte_secret_round_trips() {
    let service = "round-trip";
    let store = store(service);
    let secret = SecretKey::new(format!("Bearer {}", "x".repeat(4096)));
    store.set("header", &secret).unwrap();
    assert_eq!(stored_accounts(service).len(), 5, "a manifest and parts");
    assert!(store.get("header").unwrap() == Some(secret));
    store.delete("header").unwrap();
    assert_eq!(store.get("header").unwrap(), None);
    assert!(stored_accounts(service).is_empty());
}

#[cfg(windows)]
#[test]
fn deleting_a_secret_that_lost_a_part_leaves_nothing() {
    let service = "lost-part";
    let store = store(service);
    store
        .set("header", &SecretKey::new("x".repeat(4096)))
        .unwrap();
    let first_part = stored_accounts(service)
        .into_iter()
        .find(|account| account.ends_with("-0"))
        .expect("the secret is split");
    passwords()
        .lock()
        .unwrap()
        .remove(&(service.to_owned(), first_part));

    assert_eq!(store.get("header").unwrap(), None);
    store.delete("header").unwrap();
    assert!(stored_accounts(service).is_empty());
}

/// The names of the parts are longer than the account name, so near the limit only a
/// secret that fits into one credential can be stored.
#[cfg(windows)]
#[test]
fn account_name_without_room_for_parts_can_be_stored_and_deleted() {
    let service = "no-room-for-parts";
    let store = store(service);
    let account = "n".repeat(MAX_ACCOUNT_BYTES - 10);
    store.set(&account, &SecretKey::new("short")).unwrap();

    let err = store
        .set(&account, &SecretKey::new("x".repeat(4096)))
        .unwrap_err();
    let part_suffix = "#shale-split-a-0".len();
    assert!(
        matches!(
            err,
            CoreError::SecretAccountTooLong { max_bytes } if max_bytes == MAX_ACCOUNT_BYTES - part_suffix
        ),
        "{err:?}"
    );
    assert_eq!(store.get(&account).unwrap().unwrap().expose(), "short");

    store.delete(&account).unwrap();
    assert!(stored_accounts(service).is_empty());
}

/// Bytes that are not UTF-16 were not written by Shale. They cannot be read, but it
/// must stay possible to replace or delete them.
#[cfg(windows)]
#[test]
fn undecodable_credential_can_be_replaced_and_deleted() {
    let service = "undecodable";
    let store = store(service);
    let key = (service.to_owned(), "header".to_owned());
    for replacement in [Some("y".repeat(4096)), Some("short".to_owned()), None] {
        passwords()
            .lock()
            .unwrap()
            .insert(key.clone(), UNDECODABLE.to_owned());
        assert!(store.get("header").is_err());
        if let Some(value) = replacement {
            let secret = SecretKey::new(value);
            store.set("header", &secret).unwrap();
            assert!(store.get("header").unwrap() == Some(secret));
        }
        store.delete("header").unwrap();
        assert!(stored_accounts(service).is_empty());
    }
}

/// Other platforms have no such limit and store every secret in one entry, so there
/// the limited mock shows how a length rejection is reported.
#[cfg(not(windows))]
#[test]
fn length_rejection_is_not_reported_as_an_unavailable_store() {
    let err = store("rejection")
        .set("header", &SecretKey::new("x".repeat(4096)))
        .unwrap_err();
    assert!(matches!(err, CoreError::SecretTooLong(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("2560"), "{message}");
    assert!(!message.contains("unavailable"), "{message}");
}
