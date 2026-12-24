//! Finished replies that could not be written to SQLite (full disk, read-only volume).
//!
//! They stay in memory, are marked as not saved in the UI, and are written again with growing
//! pauses, after the next reply that saves, and when Shale quits. Every attempt overwrites the
//! whole row, so text that an earlier checkpoint stored is never added twice.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use shale_core::{ConversationId, ConversationTree, CoreEvent, Message, MessageId};
use tokio::sync::Mutex as AsyncMutex;

use super::*;

const FIRST_RETRY_PAUSE: Duration = Duration::from_secs(1);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(60);

pub(super) struct UnsavedReply {
    message: Message,
    /// Set once the turn that produced the reply is completely finished. Saving it earlier
    /// could recompute the cost summary from SQLite just before the turn adds its own cost.
    ready: bool,
}

pub(super) fn next_retry_pause(pause: Duration) -> Duration {
    pause.saturating_mul(2).min(MAX_RETRY_PAUSE)
}

impl StreamRegistry {
    /// The unsaved replies of a conversation.
    pub(super) fn unsaved_in(
        &self,
        conversation_id: ConversationId,
    ) -> impl Iterator<Item = &Message> {
        self.unsaved
            .values()
            .map(|reply| &reply.message)
            .filter(move |message| message.conversation_id == conversation_id)
    }

    /// Puts unsaved replies into a tree that may come from SQLite, which has older text.
    pub(super) fn overlay_unsaved(
        &self,
        conversation_id: ConversationId,
        tree: &mut ConversationTree,
    ) {
        for unsaved in self.unsaved_in(conversation_id) {
            if let Some(message) = tree.get_mut(unsaved.id) {
                message.clone_from(unsaved);
            }
        }
    }
}

/// Writes the final state of a reply. If that fails, the reply is kept for later attempts and
/// the user is told.
///
/// Returns `false` if the conversation was deleted meanwhile, so the turn has nothing left to
/// finish. Otherwise the caller finalizes the stream and then calls
/// [`EngineState::retry_unsaved_reply`].
pub(super) async fn save_finished_reply(
    state: &Arc<EngineState>,
    message: &Message,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) -> bool {
    let conversation_id = message.conversation_id;
    let is_gone =
        || suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id);

    let _persist_guard = persist_lock.lock().await;
    if is_gone() {
        return false;
    }
    let store = Arc::clone(&state.store);
    let snapshot = message.clone();
    let result = tokio::task::spawn_blocking(move || store.update_message(&snapshot)).await;
    // The stream stays registered until it is finalized. From here on only whole-row writes may
    // touch the message: a flush would append the text after the last checkpoint a second time.
    state.mark_stream_persisted(
        conversation_id,
        message.id,
        message.content.len(),
        message.reasoning.as_deref().map_or(0, str::len),
    );
    let error = match result {
        Ok(Ok(())) => {
            state.wake_unsaved_retry();
            return true;
        }
        Ok(Err(shale_store::StoreError::NotFound { .. })) if is_gone() => return false,
        Ok(Err(err @ shale_store::StoreError::NotFound { .. })) => {
            // The row itself is missing, so trying again cannot help.
            state.report_persistence_error("Failed to save the finished reply", err);
            return true;
        }
        Ok(Err(err)) => err.to_string(),
        Err(err) => err.to_string(),
    };

    tracing::error!(
        error,
        message_id = %message.id,
        "could not save a finished reply; keeping it in memory"
    );
    if let Ok(mut reg) = state.streams.lock() {
        reg.unsaved.insert(
            message.id,
            UnsavedReply {
                message: message.clone(),
                ready: false,
            },
        );
    }
    state.notify(
        NotificationLevel::Error,
        "Reply Not Saved",
        format!(
            "{error}. The reply is only in memory. Shale keeps trying to save it; copy it if \
             you need to quit before that works."
        ),
    );
    true
}

impl EngineState {
    /// Starts the later attempts for a reply that [`save_finished_reply`] could not write.
    /// Does nothing for a saved reply.
    pub(super) fn retry_unsaved_reply(self: &Arc<Self>, message_id: MessageId) {
        let Ok(mut reg) = self.streams.lock() else {
            return;
        };
        let Some(reply) = reg.unsaved.get_mut(&message_id) else {
            return;
        };
        reply.ready = true;
        if !std::mem::replace(&mut reg.unsaved_retry_running, true) {
            let state = Arc::clone(self);
            tokio::spawn(async move { state.run_unsaved_retries().await });
        }
    }

    /// Makes the retry task try now, because storage has just accepted a write.
    fn wake_unsaved_retry(&self) {
        if let Ok(reg) = self.streams.lock()
            && reg.unsaved_retry_running
        {
            reg.unsaved_retry.notify_one();
        }
    }

    /// Drops the unsaved replies of a conversation that was deleted.
    pub(super) fn forget_unsaved_replies(&self, conversation_id: ConversationId) {
        if let Ok(mut reg) = self.streams.lock() {
            reg.unsaved
                .retain(|_, reply| reply.message.conversation_id != conversation_id);
        }
    }

    async fn run_unsaved_retries(self: Arc<Self>) {
        let Ok(wake) = self
            .streams
            .lock()
            .map(|reg| Arc::clone(&reg.unsaved_retry))
        else {
            return;
        };
        let mut pause = FIRST_RETRY_PAUSE;
        loop {
            tokio::select! {
                biased;
                // `shutdown_engine` makes the last attempt.
                () = self.shutdown.cancelled() => return,
                () = wake.notified() => {}
                () = tokio::time::sleep(pause) => {}
            }

            let saved = self.save_unsaved_replies(false).await;
            if saved.is_empty() {
                pause = next_retry_pause(pause);
            } else {
                pause = FIRST_RETRY_PAUSE;
                self.notify(
                    NotificationLevel::Success,
                    "Reply Saved",
                    "Storage works again, and the replies kept in memory are being saved.",
                );
                for conversation_id in saved {
                    self.emit_conversation_summary_updated(conversation_id)
                        .await;
                }
                // The turn already counted its cost. Recomputing the totals from SQLite
                // replaces them, so the reply is neither missing nor counted twice.
                self.emit_cost_summary().await;
            }

            let Ok(mut reg) = self.streams.lock() else {
                return;
            };
            if !reg.unsaved.values().any(|reply| reply.ready) {
                reg.unsaved_retry_running = false;
                return;
            }
        }
    }

    /// Tries once to write the unsaved replies and returns the conversations of those that were
    /// saved. `quitting` includes replies whose turn is still finishing.
    pub(super) async fn save_unsaved_replies(
        self: &Arc<Self>,
        quitting: bool,
    ) -> HashSet<ConversationId> {
        let pending: Vec<Message> = {
            let Ok(reg) = self.streams.lock() else {
                return HashSet::new();
            };
            reg.unsaved
                .values()
                .filter(|reply| reply.ready || quitting)
                .map(|reply| &reply.message)
                .filter(|message| !reg.deleted_conversations.contains(&message.conversation_id))
                .cloned()
                .collect()
        };

        let mut saved = HashSet::new();
        for message in pending {
            let store = Arc::clone(&self.store);
            let (message, result) = match tokio::task::spawn_blocking(move || {
                let result = store.update_message(&message);
                (message, result)
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    tracing::error!(error = %err, "saving a kept reply panicked");
                    continue;
                }
            };
            match result {
                Ok(()) => {
                    let Ok(mut reg) = self.streams.lock() else {
                        return saved;
                    };
                    if reg.unsaved.remove(&message.id).is_none() {
                        continue;
                    }
                    // Lock order is `streams` before `tree_cache`, as in `finalize_stream_and_emit`.
                    self.update_cached_message(message.conversation_id, &message);
                    self.emit(CoreEvent::ReplySaveStateChanged {
                        conversation_id: message.conversation_id,
                        message_id: message.id,
                        saved: true,
                    });
                    saved.insert(message.conversation_id);
                }
                Err(shale_store::StoreError::NotFound { .. }) => {
                    // Its conversation was deleted, so there is nothing left to save.
                    if let Ok(mut reg) = self.streams.lock() {
                        reg.unsaved.remove(&message.id);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        message_id = %message.id,
                        quitting,
                        "a finished reply still cannot be saved"
                    );
                }
            }
        }
        saved
    }
}
