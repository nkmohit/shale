//! Bounded, expiring copies of recently finished replies.

use std::collections::HashMap;
use std::sync::Arc;

use shale_core::{ConversationId, Message, MessageId};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::tree_cache::estimate_message_bytes;
use super::*;

/// Recently finished stream message kept briefly to overlay stale `load_tree` snapshots.
pub(super) struct TerminalStreamSnapshot {
    pub(super) seq: u64,
    pub(super) message: Message,
    estimated_bytes: usize,
    expires_at: Instant,
}

/// The last finished reply of each conversation, limited by count, bytes and age.
///
/// These copies only bridge tree reads that began before the reply was saved, so any of them
/// may be dropped. Replies that SQLite refused are kept in [`StreamRegistry::unsaved`], which
/// has no limit.
#[derive(Default)]
pub(super) struct TerminalSnapshots {
    entries: HashMap<ConversationId, TerminalStreamSnapshot>,
    latest_seq: u64,
    /// Wakes [`run_terminal_snapshot_expiry`], which sleeps while nothing is kept.
    recorded: Arc<Notify>,
}

impl TerminalSnapshots {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn latest_seq(&self) -> u64 {
        self.latest_seq
    }

    pub(super) fn get(&self, conversation_id: &ConversationId) -> Option<&TerminalStreamSnapshot> {
        self.entries.get(conversation_id)
    }

    pub(super) fn remove(&mut self, conversation_id: &ConversationId) {
        self.entries.remove(conversation_id);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    /// Bytes held by all snapshots. Each was measured once, when it was recorded.
    pub(super) fn total_bytes(&self) -> usize {
        self.entries.values().fold(0, |bytes: usize, snapshot| {
            bytes.saturating_add(snapshot.estimated_bytes)
        })
    }

    pub(super) fn record(&mut self, conversation_id: ConversationId, message: Message) {
        self.latest_seq = self.latest_seq.saturating_add(1);
        let snapshot = TerminalStreamSnapshot {
            seq: self.latest_seq,
            estimated_bytes: estimate_message_bytes(&message),
            message,
            expires_at: Instant::now() + TERMINAL_SNAPSHOT_TTL,
        };
        self.entries.insert(conversation_id, snapshot);

        // The new snapshot has the highest `seq`, so it is never the one dropped here.
        while self.entries.len() > 1
            && (self.entries.len() > MAX_TERMINAL_SNAPSHOTS
                || self.total_bytes() > MAX_TERMINAL_SNAPSHOT_BYTES)
        {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, snapshot)| snapshot.seq)
                .map(|(&id, _)| id);
            let Some(oldest_id) = oldest else {
                break;
            };
            self.entries.remove(&oldest_id);
        }
        self.recorded.notify_one();
    }

    /// Lets tests reach the end of [`TERMINAL_SNAPSHOT_TTL`] without waiting for it.
    #[cfg(test)]
    pub(super) fn make_all_due(&mut self) {
        for snapshot in self.entries.values_mut() {
            snapshot.expires_at = Instant::now();
        }
    }

    fn next_expiry(&self) -> Option<Instant> {
        self.entries.values().map(|snap| snap.expires_at).min()
    }

    /// Returns the conversations whose snapshot is due, giving each another full lifetime.
    /// The caller removes a snapshot once its reply is known to be saved, so one that could
    /// not be checked comes up again later.
    fn take_due(&mut self, now: Instant) -> Vec<(ConversationId, u64)> {
        self.entries
            .iter_mut()
            .filter(|(_, snapshot)| snapshot.expires_at <= now)
            .map(|(&id, snapshot)| {
                snapshot.expires_at = now + TERMINAL_SNAPSHOT_TTL;
                (id, snapshot.seq)
            })
            .collect()
    }
}

/// Releases snapshots when their time is up. Does not wake while there are none.
pub(super) async fn run_terminal_snapshot_expiry(state: Arc<EngineState>) {
    let Ok(recorded) = state
        .streams
        .lock()
        .map(|reg| Arc::clone(&reg.last_terminal.recorded))
    else {
        return;
    };
    loop {
        let next_expiry = state
            .streams
            .lock()
            .ok()
            .and_then(|reg| reg.last_terminal.next_expiry());
        let wait = async {
            match next_expiry {
                Some(expires_at) => tokio::time::sleep_until(expires_at).await,
                None => recorded.notified().await,
            }
        };
        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            () = wait => {}
        }

        let due = state
            .streams
            .lock()
            .map(|mut reg| reg.last_terminal.take_due(Instant::now()))
            .unwrap_or_default();
        for (conversation_id, seq) in due {
            // On the conversation's lane, every command that read the tree before now has
            // finished, and no other command can change the message during the check.
            let task_state = Arc::clone(&state);
            state.enqueue_conversation_task(conversation_id, async move {
                task_state
                    .release_terminal_snapshot(conversation_id, seq)
                    .await;
            });
        }
    }
}

impl EngineState {
    /// Drops snapshot `seq` after making sure that the finished reply is kept elsewhere.
    ///
    /// A reply in [`StreamRegistry::unsaved`] has its own retries, so nothing is written for it
    /// here. A crashed stream whose save failed is not in that list. Its snapshot is written
    /// first, or the next command would mark the reply as cancelled.
    async fn release_terminal_snapshot(&self, conversation_id: ConversationId, seq: u64) {
        let finished = {
            let Ok(mut reg) = self.streams.lock() else {
                return;
            };
            match reg.last_terminal.get(&conversation_id) {
                // A running stream may be continuing this very message. It records its own
                // snapshot when it ends, and until then this one comes up again.
                Some(snapshot)
                    if snapshot.seq == seq && !reg.active.contains_key(&conversation_id) =>
                {
                    if reg.unsaved.contains_key(&snapshot.message.id) {
                        reg.last_terminal.remove(&conversation_id);
                        return;
                    }
                    snapshot.message.clone()
                }
                _ => return,
            }
        };

        let store = Arc::clone(&self.store);
        let saved = tokio::task::spawn_blocking(move || save_if_unfinished(&store, finished)).await;
        match saved {
            Ok(Ok(repaired)) => {
                if let Some(message) = repaired {
                    self.update_cached_message(conversation_id, &message);
                }
                if let Ok(mut reg) = self.streams.lock()
                    && reg
                        .last_terminal
                        .get(&conversation_id)
                        .is_some_and(|snapshot| snapshot.seq == seq)
                {
                    reg.last_terminal.remove(&conversation_id);
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "could not confirm that a finished reply was saved");
            }
            Err(err) => tracing::error!(error = %err, "finished reply check panicked"),
        }
    }
}

/// Writes `finished` if its row still says that the reply is being generated, and returns it
/// in that case. A deleted row needs no write.
fn save_if_unfinished(
    store: &Store,
    finished: Message,
) -> shale_store::StoreResult<Option<Message>> {
    let id: MessageId = finished.id;
    match store.get_message(id) {
        Ok(stored) if stored.status.is_in_progress() => {
            store.update_message(&finished)?;
            Ok(Some(finished))
        }
        Ok(_) | Err(shale_store::StoreError::NotFound { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}
