//! Finished replies that could not be written to SQLite (full disk, read-only volume).
//!
//! They stay in memory, are marked as not saved in the UI, and are written again with growing
//! pauses, after the next reply that saves, and when Shale quits. Every attempt overwrites the
//! whole row, so text that an earlier checkpoint stored is never added twice.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use shale_core::{ConversationId, ConversationTree, CoreEvent, Message, MessageId, UsageRecord};
use tokio::sync::Mutex as AsyncMutex;

use super::resume::RunUsage;
use super::*;

const FIRST_RETRY_PAUSE: Duration = Duration::from_secs(1);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(60);

pub(super) struct UnsavedReply {
    pub(super) message: Message,
    /// How the usage of the run is counted once the reply can be saved.
    pub(super) counted: RunUsage,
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
    counted: &RunUsage,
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
    let to_save = counted.clone();
    let result = tokio::task::spawn_blocking(move || to_save.save(&store, &snapshot)).await;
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
                counted: counted.clone(),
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
    pub(super) async fn forget_unsaved_replies(self: &Arc<Self>, conversation_id: ConversationId) {
        self.drop_unsaved(move |message| message.conversation_id == conversation_id)
            .await;
    }

    /// Drops unsaved replies that the user deleted on their own.
    pub(super) async fn forget_unsaved_messages(self: &Arc<Self>, ids: &[MessageId]) {
        let ids = ids.to_vec();
        self.drop_unsaved(move |message| ids.contains(&message.id))
            .await;
    }

    async fn drop_unsaved(
        self: &Arc<Self>,
        is_deleted: impl Fn(&Message) -> bool + Send + 'static,
    ) {
        let any = self
            .streams
            .lock()
            .is_ok_and(|reg| reg.unsaved.values().any(|reply| is_deleted(&reply.message)));
        if !any {
            return;
        }
        let state = Arc::clone(self);
        let recorded = tokio::task::spawn_blocking(move || {
            let Ok(write) = state
                .streams
                .lock()
                .map(|reg| Arc::clone(&reg.unsaved_write))
            else {
                return;
            };
            // A save that is under way stores the usage too, so let it take its reply off the
            // list first.
            let _write_guard = write.lock();
            let dropped: Vec<UnsavedReply> = {
                let Ok(mut reg) = state.streams.lock() else {
                    return;
                };
                reg.unsaved
                    .extract_if(|_, reply| is_deleted(&reply.message))
                    .map(|(_, reply)| reply)
                    .collect()
            };
            for reply in dropped {
                record_lost_usage(&state.store, reply);
            }
        })
        .await;
        if let Err(err) = recorded {
            tracing::error!(error = %err, "recording the usage of dropped replies panicked");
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
        let pending: Vec<MessageId> = {
            let Ok(reg) = self.streams.lock() else {
                return HashSet::new();
            };
            reg.unsaved
                .iter()
                .filter(|(_, reply)| reply.ready || quitting)
                .filter(|(_, reply)| {
                    !reg.deleted_conversations
                        .contains(&reply.message.conversation_id)
                })
                .map(|(&id, _)| id)
                .collect()
        };

        let mut saved = HashSet::new();
        for message_id in pending {
            let state = Arc::clone(self);
            match tokio::task::spawn_blocking(move || state.save_unsaved_reply_blocking(message_id))
                .await
            {
                Ok(Ok(conversation_id)) => saved.extend(conversation_id),
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        %message_id,
                        quitting,
                        "a finished reply still cannot be saved"
                    );
                }
                Err(err) => tracing::error!(error = %err, "saving a kept reply panicked"),
            }
        }
        saved
    }

    /// Writes one unsaved reply as a whole and takes it off the list. Returns its conversation,
    /// or `None` if the list does not hold it (any more).
    pub(super) fn save_unsaved_reply_blocking(
        &self,
        message_id: MessageId,
    ) -> shale_store::StoreResult<Option<ConversationId>> {
        let Ok(write) = self
            .streams
            .lock()
            .map(|reg| Arc::clone(&reg.unsaved_write))
        else {
            return Ok(None);
        };
        let _write_guard = write.lock();
        let Some((message, counted)) = self.streams.lock().ok().and_then(|reg| {
            let reply = reg.unsaved.get(&message_id)?;
            Some((reply.message.clone(), reply.counted.clone()))
        }) else {
            return Ok(None);
        };
        let result = counted.save(&self.store, &message);
        let gone = matches!(result, Err(shale_store::StoreError::NotFound { .. }));
        if !gone {
            result?;
        }
        let Ok(mut reg) = self.streams.lock() else {
            return Ok(None);
        };
        let Some(reply) = reg.unsaved.remove(&message_id) else {
            return Ok(None);
        };
        if gone {
            // It was deleted, so there is nothing left to save.
            drop(reg);
            record_lost_usage(&self.store, reply);
            return Ok(None);
        }
        // Lock order is `streams` before `tree_cache`, as in `finalize_stream_and_emit`.
        self.update_cached_message(message.conversation_id, &message);
        self.emit(CoreEvent::ReplySaveStateChanged {
            conversation_id: message.conversation_id,
            message_id,
            saved: true,
        });
        Ok(Some(message.conversation_id))
    }
}

/// Puts the usage of a reply that will never be saved into the ledger. The totals on screen
/// already include it.
fn record_lost_usage(store: &shale_store::Store, reply: UnsavedReply) {
    let UnsavedReply {
        message, counted, ..
    } = reply;
    let record = match counted {
        RunUsage::Added(added) => added.map(|record| *record),
        RunUsage::WholeMessage => whole_message_usage(&message),
    };
    if let Some(record) = record
        && let Err(err) = store.record_usage(&record)
    {
        tracing::warn!(error = %err, "could not record the usage of a dropped reply");
    }
}

fn whole_message_usage(message: &Message) -> Option<UsageRecord> {
    Some(UsageRecord {
        source: shale_core::UsageSource::Chat,
        provider_kind: message.provider_id?,
        model_id: message.model_id.clone()?,
        occurred_at: message.created_at.min(chrono::Utc::now()),
        usage: message.usage?,
        generated_images: message.generated_image_count(),
        cost_usd: message.estimated_cost_usd(),
        pricing: message.pricing,
    })
}
