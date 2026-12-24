//! Keeps a chat that crashes Shale from being opened again at every launch.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use shale_store::Store;

/// Setting that exists while the chat of the last session is being opened.
const CHAT_RESTORE_SETTING_KEY: &str = "ui.session.opening_chat.v1";

/// A mark in the store that says "a chat is being opened at launch".
///
/// The engine sets it before it loads the chat, and the app clears it once the chat
/// was drawn or Shale quits normally. If it is still there at the next launch, Shale
/// ended in between, most likely because of that chat.
#[derive(Debug)]
pub struct ChatRestoreMark {
    /// Weak, because shutdown waits until every other user has released the store.
    store: Weak<Store>,
    is_set: AtomicBool,
    /// Held while writing. `true` once Shale is quitting and the mark must stay clear.
    closed: Mutex<bool>,
}

impl ChatRestoreMark {
    #[must_use]
    pub fn new(store: &Arc<Store>) -> Arc<Self> {
        Arc::new(Self {
            store: Arc::downgrade(store),
            is_set: AtomicBool::new(false),
            closed: Mutex::new(false),
        })
    }

    /// Whether the last launch ended while it was opening a chat. The mark then stays
    /// set until [`Self::clear`]. Blocks on SQLite.
    #[must_use]
    pub fn left_by_last_launch(&self) -> bool {
        let Some(store) = self.store.upgrade() else {
            return false;
        };
        let left = store
            .get_setting(CHAT_RESTORE_SETTING_KEY)
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "failed to check how the last launch ended");
                None
            })
            .is_some();
        self.is_set.store(left, Ordering::Release);
        left
    }

    /// Whether there is something to clear. Never blocks.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.is_set.load(Ordering::Acquire)
    }

    /// Marks that a chat is about to be opened. Blocks on SQLite.
    pub fn set(&self) {
        let closed = self.closed.lock().unwrap_or_else(PoisonError::into_inner);
        if *closed {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        match store.set_setting(CHAT_RESTORE_SETTING_KEY, "true") {
            Ok(()) => self.is_set.store(true, Ordering::Release),
            Err(err) => tracing::warn!(error = %err, "failed to mark the chat being opened"),
        }
    }

    /// Records that opening the chat did not end Shale. Blocks on SQLite.
    pub fn clear(&self) {
        let _closed = self.closed.lock().unwrap_or_else(PoisonError::into_inner);
        self.remove();
    }

    /// Like [`Self::clear`], but later calls of [`Self::set`] do nothing.
    pub fn clear_at_quit(&self) {
        let mut closed = self.closed.lock().unwrap_or_else(PoisonError::into_inner);
        *closed = true;
        self.remove();
    }

    fn remove(&self) {
        if !self.is_set() {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        match store.delete_setting(CHAT_RESTORE_SETTING_KEY) {
            Ok(_) => self.is_set.store(false, Ordering::Release),
            Err(err) => tracing::warn!(error = %err, "failed to clear the opened chat's mark"),
        }
    }
}
