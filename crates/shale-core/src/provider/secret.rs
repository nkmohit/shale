//! API keys in memory and the interface to the store that keeps them.

use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};

use crate::error::CoreResult;

/// Sensitive API key wrapper that redacts itself in [`Debug`] and [`Display`],
/// refuses serialization, and zeroes its memory on [`Drop`].
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    /// Wraps a raw secret string.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the underlying secret value at the point of authenticated use.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Returns `true` if the secret is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the byte length of the secret.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        // Move the backing buffer out so we can overwrite every allocated byte
        // (including spare capacity beyond `len`) with volatile writes before
        // releasing memory.
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        let cap = bytes.capacity();
        let ptr = bytes.as_mut_ptr();
        for offset in 0..cap {
            // SAFETY: `ptr` is uniquely owned by `bytes` and valid for writes
            // across `0..cap` bytes. `write_volatile` prevents dead-store elimination.
            unsafe {
                std::ptr::write_volatile(ptr.add(offset), 0u8);
            }
        }
        compiler_fence(Ordering::SeqCst);
        bytes.clear();
    }
}

/// Abstract secret storage backend implemented by OS keychain or in-memory test stores.
pub trait SecretStore: Send + Sync {
    /// Retrieves the secret stored under `account`, if present.
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>>;

    /// Stores or overwrites the secret under `account`.
    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()>;

    /// Deletes the secret stored under `account`. Succeeds if already absent.
    fn delete(&self, account: &str) -> CoreResult<()>;

    /// Returns `true` if a non-empty secret exists for `account`.
    fn has(&self, account: &str) -> CoreResult<bool> {
        Ok(self.get(account)?.is_some_and(|k| !k.is_empty()))
    }

    /// Returns `true` if stored secrets survive an application restart.
    ///
    /// Callers must check this before removing the only other copy of a
    /// credential. The default is the safe answer for volatile stores.
    fn is_persistent(&self) -> bool {
        false
    }

    /// Writes a change of `account` that so far exists only in this session to
    /// persistent storage, and fails if that is rejected. Does nothing if there is
    /// no such change or persistent storage is not in use.
    ///
    /// Saving a form that keeps an existing secret calls this, so that a value
    /// the user never typed again is not reported as saved while it is still only
    /// in memory. The one exception is a user who declines to create a place to
    /// save it: that succeeds, and [`Self::is_session_only`] stays `true`.
    fn persist_session_change(&self, _account: &str) -> CoreResult<()> {
        Ok(())
    }

    /// Whether the store holds a secret for `account` in memory only, so that it
    /// is lost on restart. `false` if it holds none, or holds it persistently.
    ///
    /// Check this after a successful write, so that the secret is not reported as
    /// saved for good.
    fn is_session_only(&self, _account: &str) -> bool {
        false
    }

    /// Returns `true` if persistent storage is known to accept a secret for a new
    /// account without asking the user first.
    ///
    /// This is checked only after a later save or removal of a secret. If it is
    /// `true` then, secrets that the user declined to create a place for are written
    /// too, so a store that can report such a refusal must implement it.
    fn stores_new_secrets_without_prompt(&self) -> bool {
        false
    }

    /// Whether a saved secret for `account` may exist although [`Self::get`] finds none, because
    /// persistent storage has not answered or cannot be reached.
    fn may_miss_saved_secret(&self, _account: &str) -> bool {
        false
    }

    /// Starts a group of changes that may need to be undone, for stores that
    /// cannot currently see every persisted secret.
    ///
    /// Normally `get` returns the true prior value, so callers can undo a change
    /// by writing that value back, and this returns `None`. While persistent
    /// storage is out of reach, an existing secret looks absent, and "restoring"
    /// that absence would delete it. Such a store returns a transaction that
    /// knows how to undo its own changes.
    fn begin_transaction(&self) -> Option<Box<dyn SecretTransaction + '_>> {
        None
    }
}

/// Undoable group of changes returned by [`SecretStore::begin_transaction`].
///
/// Changes apply immediately. Dropping the transaction keeps them. Other methods
/// of the store must not be called on the same thread while it is alive.
pub trait SecretTransaction {
    /// Stores or overwrites the secret under `account`.
    fn set(&mut self, account: &str, secret: &SecretKey) -> CoreResult<()>;

    /// Deletes the secret stored under `account`. Succeeds if already absent.
    fn delete(&mut self, account: &str) -> CoreResult<()>;

    /// Undoes every change made through this transaction.
    fn rollback(self: Box<Self>);
}
