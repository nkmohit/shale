//! Unsent composer drafts of every chat, from the moment a window reports them until the message
//! is saved.
//!
//! The book is the one owner of a chat's draft. It keeps what each window shows apart, together
//! with messages that are on their way into the conversation, and stores the sum of all parts. So
//! a draft survives a crash, a failed send and a second window on the same chat, and no part of
//! it can appear twice.
//!
//! Changes are queued in the order the engine receives them and applied off the command loop. A
//! draft that cannot be written stays in memory and is tried again with the next change and at
//! shutdown.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use shale_core::{
    AppCommand, Attachment, AttachmentId, ConversationId, CoreEvent, NotificationLevel,
    UnsentDraft, WindowId,
};
use shale_store::{Store, StoreResult};

use super::EngineState;
use super::image_metadata::clean_message_images;
use super::scheduler::LaneKey;

/// The chat a draft belongs to, or `None` for the composer without an open chat.
type Slot = Option<ConversationId>;

/// What became of a message passed to [`EngineState::begin_send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendOutcome {
    /// It is in the conversation, so the draft must forget it.
    Saved,
    /// It is not in the conversation, so it is a draft again.
    Rejected,
    /// Its chat could not be created, and the window that sent it has taken it back.
    KeptByWindow,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the queue holds only a few changes, and only for a moment"
)]
enum DraftChange {
    /// [`AppCommand::SaveComposerDraft`], [`AppCommand::LoadComposerDraft`] or
    /// [`AppCommand::AddDraftAttachment`].
    Command(AppCommand),
    BeginSend {
        send_id: u64,
        slot: Slot,
        message: UnsentDraft,
    },
    FinishSend {
        send_id: u64,
        conversation_id: ConversationId,
        outcome: SendOutcome,
    },
    Forget(ConversationId),
}

/// See the [module documentation](self).
#[derive(Default)]
pub(super) struct DraftBook {
    queue: Mutex<VecDeque<DraftChange>>,
    entries: Mutex<Entries>,
    next_send_id: AtomicU64,
}

#[derive(Default)]
struct Entries {
    drafts: HashMap<Slot, DraftEntry>,
    /// Set after a failed write has been reported, so that a full disk does not raise a
    /// notification after every pause in typing.
    failure_reported: bool,
    /// Sent once the changes that caused them are stored.
    events: Vec<CoreEvent>,
}

/// All parts of one chat's draft, oldest first.
#[derive(Default)]
struct DraftEntry {
    /// Shown in no window: written earlier, or returned after a failed send.
    unclaimed: UnsentDraft,
    /// Messages the engine has accepted but not saved yet.
    sending: Vec<(u64, UnsentDraft)>,
    windows: Vec<(WindowId, WindowDraft)>,
    /// What the store holds. `None` until it could be read, and nothing is written before that.
    stored: Option<StoredDraft>,
}

#[derive(Default)]
struct WindowDraft {
    /// Given to the window, which has not confirmed yet that its composer includes it.
    handed_out: UnsentDraft,
    contents: UnsentDraft,
}

/// Enough to tell whether a write is needed, without a second copy of large attachments.
#[derive(Default, PartialEq, Eq)]
struct StoredDraft {
    text: String,
    attachments: Vec<AttachmentId>,
}

impl StoredDraft {
    fn of(draft: &UnsentDraft) -> Self {
        Self {
            text: draft.text.clone(),
            attachments: draft.attachments.iter().map(|a| a.id).collect(),
        }
    }
}

impl DraftEntry {
    /// Reads the stored draft on first use.
    fn read_stored(&mut self, store: &Store, slot: Slot) -> StoreResult<()> {
        if self.stored.is_none() {
            let draft = store.composer_draft(slot)?;
            self.stored = Some(StoredDraft::of(&draft));
            self.unclaimed = draft.followed_by(std::mem::take(&mut self.unclaimed));
        }
        Ok(())
    }

    fn window(&mut self, window_id: WindowId) -> &mut WindowDraft {
        let index = self
            .windows
            .iter()
            .position(|(id, _)| *id == window_id)
            .unwrap_or_else(|| {
                self.windows.push((window_id, WindowDraft::default()));
                self.windows.len() - 1
            });
        &mut self.windows[index].1
    }

    fn whole(&self) -> UnsentDraft {
        let sending = self.sending.iter().map(|(_, message)| message);
        let shown = self
            .windows
            .iter()
            .flat_map(|(_, window)| [&window.handed_out, &window.contents]);
        sending
            .chain(shown)
            .cloned()
            .fold(self.unclaimed.clone(), UnsentDraft::followed_by)
    }

    fn write(&mut self, store: &Store, slot: Slot) -> StoreResult<()> {
        self.read_stored(store, slot)?;
        let mut draft = self.whole();
        let wanted = if draft.is_empty() {
            StoredDraft::default()
        } else {
            StoredDraft::of(&draft)
        };
        let Some(stored) = &self.stored else {
            return Ok(());
        };
        if *stored == wanted {
            return Ok(());
        }
        let write_attachments = stored.attachments != wanted.attachments;
        if write_attachments {
            // As for messages, private image metadata never reaches the disk. An image that
            // cannot be cleaned stays in the composer but is not stored. Sending it will say so.
            clean_message_images(&mut String::new(), &mut draft.attachments);
        }
        if store.save_composer_draft(slot, &draft, write_attachments)? {
            self.stored = Some(wanted);
        }
        Ok(())
    }
}

impl Entries {
    /// Applies one change and returns the slots it may have altered in the store.
    fn apply(&mut self, state: &EngineState, change: DraftChange) -> Vec<Slot> {
        match change {
            DraftChange::Command(AppCommand::SaveComposerDraft {
                window_id,
                conversation_id: slot,
                text,
                attachments,
                includes_loaded,
                closing,
            }) => {
                let entry = self.drafts.entry(slot).or_default();
                let window = entry.window(window_id);
                window.contents.text = text;
                if let Some(attachments) = attachments {
                    window.contents.attachments = attachments;
                }
                if includes_loaded {
                    window.handed_out = UnsentDraft::default();
                }
                if closing
                    && let Some(index) = entry.windows.iter().position(|(id, _)| *id == window_id)
                {
                    let (_, window) = entry.windows.remove(index);
                    entry.unclaimed = std::mem::take(&mut entry.unclaimed)
                        .followed_by(window.handed_out)
                        .followed_by(window.contents);
                }
                vec![slot]
            }
            DraftChange::Command(AppCommand::LoadComposerDraft {
                window_id,
                conversation_id: slot,
                request_seq,
                take_new_chat_draft,
            }) => {
                let mut touched = vec![slot];
                let mut taken = UnsentDraft::default();
                if take_new_chat_draft && slot.is_some() {
                    let entry = self.drafts.entry(None).or_default();
                    match entry.read_stored(&state.store, None) {
                        Ok(()) => taken = std::mem::take(&mut entry.unclaimed),
                        Err(err) => tracing::warn!(error = %err, "could not read a draft"),
                    }
                    // After `slot`, so a crash in between leaves the text in two places and not
                    // in none.
                    touched.push(None);
                }
                let entry = self.drafts.entry(slot).or_default();
                let read = entry.read_stored(&state.store, slot);
                entry.unclaimed = std::mem::take(&mut entry.unclaimed).followed_by(taken);
                if let Err(err) = read {
                    // Unanswered, the window goes on reporting that it lacks the stored part.
                    state.notify(
                        NotificationLevel::Error,
                        "Draft Not Loaded",
                        format!("Could not load the unsent draft of this chat: {err}"),
                    );
                    return touched;
                }
                let unclaimed = std::mem::take(&mut entry.unclaimed);
                let window = entry.window(window_id);
                window.handed_out = unclaimed.followed_by(std::mem::take(&mut window.handed_out));
                self.events.push(CoreEvent::ComposerDraftLoaded {
                    window_id,
                    request_seq,
                    draft: window.handed_out.clone(),
                });
                touched
            }
            DraftChange::Command(AppCommand::AddDraftAttachment {
                conversation_id: slot,
                attachment,
            }) => {
                let entry = self.drafts.entry(slot).or_default();
                entry.unclaimed = std::mem::take(&mut entry.unclaimed).followed_by(UnsentDraft {
                    text: String::new(),
                    attachments: vec![attachment],
                });
                vec![slot]
            }
            DraftChange::Command(_) => Vec::new(),
            DraftChange::BeginSend {
                send_id,
                slot,
                message,
            } => {
                let entry = self.drafts.entry(slot).or_default();
                entry.sending.push((send_id, message));
                Vec::new()
            }
            DraftChange::FinishSend {
                send_id,
                conversation_id,
                outcome,
            } => {
                let mut touched = vec![Some(conversation_id)];
                // A first message waits in the draft without a chat until its chat exists.
                let sent = [Some(conversation_id), None].into_iter().find_map(|slot| {
                    let sending = &mut self.drafts.get_mut(&slot)?.sending;
                    let index = sending.iter().position(|(id, _)| *id == send_id)?;
                    Some((slot, sending.remove(index).1))
                });
                if let Some((slot, message)) = sent {
                    if slot.is_none() {
                        touched.push(None);
                    }
                    if outcome == SendOutcome::Rejected {
                        let entry = self.drafts.entry(Some(conversation_id)).or_default();
                        entry.unclaimed = std::mem::take(&mut entry.unclaimed).followed_by(message);
                    }
                }
                if outcome == SendOutcome::Rejected {
                    self.events
                        .push(CoreEvent::SendRejected { conversation_id });
                }
                touched
            }
            DraftChange::Forget(conversation_id) => {
                self.drafts.remove(&Some(conversation_id));
                Vec::new()
            }
        }
    }

    fn write(&mut self, state: &EngineState, slot: Slot) {
        let Some(entry) = self.drafts.get_mut(&slot) else {
            return;
        };
        match entry.write(&state.store, slot) {
            Ok(()) => {
                self.failure_reported = false;
                // The store has everything, so there is nothing to remember between windows.
                if entry.windows.is_empty() && entry.sending.is_empty() {
                    self.drafts.remove(&slot);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "could not store a composer draft");
                if !self.failure_reported {
                    self.failure_reported = true;
                    state.notify(
                        NotificationLevel::Error,
                        "Draft Not Saved",
                        format!(
                            "Unsent text is kept while Shale is open, but could not be stored: \
                             {err}"
                        ),
                    );
                }
            }
        }
    }
}

/// When to write a chat's draft while one of its messages is being saved.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    /// Wait for the outcome a moment later. Otherwise every message would be written once more,
    /// with its attachments, only to be deleted again.
    SkipWhileSending,
    Everything,
}

impl EngineState {
    fn queue_draft_change(&self, change: DraftChange) {
        self.drafts
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(change);
    }

    /// Queues one of the commands that [`DraftChange::Command`] names.
    pub(super) fn queue_draft_command(&self, command: AppCommand) {
        self.queue_draft_change(DraftChange::Command(command));
    }

    /// Applies the queued changes on a blocking thread.
    pub(super) fn spawn_draft_worker(self: &Arc<Self>) {
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Drafts, async move {
            let work = move || state.apply_draft_changes(WriteMode::SkipWhileSending);
            if let Err(err) = tokio::task::spawn_blocking(work).await {
                tracing::error!(error = %err, "draft worker panicked");
            }
        });
    }

    /// Keeps a message in the draft of `slot` until [`Self::finish_send`] tells how saving it
    /// went. The slot is `None` for a message whose chat does not exist yet.
    /// Without that call, for example because the application quits first, it is stored as a
    /// draft.
    pub(super) fn begin_send(&self, slot: Slot, content: &str, attachments: &[Attachment]) -> u64 {
        let send_id = self.drafts.next_send_id.fetch_add(1, Ordering::Relaxed);
        self.queue_draft_change(DraftChange::BeginSend {
            send_id,
            slot,
            message: UnsentDraft {
                text: content.to_owned(),
                attachments: attachments.to_vec(),
            },
        });
        send_id
    }

    /// Ends [`Self::begin_send`]. Reads and writes the store, so call it on a blocking thread.
    pub(super) fn finish_send(
        &self,
        send_id: u64,
        conversation_id: ConversationId,
        outcome: SendOutcome,
    ) {
        self.queue_draft_change(DraftChange::FinishSend {
            send_id,
            conversation_id,
            outcome,
        });
        self.apply_draft_changes(WriteMode::SkipWhileSending);
    }

    /// Drops what is held in memory for a deleted chat. The store deletes its part with the chat.
    pub(super) fn forget_drafts(self: &Arc<Self>, conversation_id: ConversationId) {
        self.queue_draft_change(DraftChange::Forget(conversation_id));
        self.spawn_draft_worker();
    }

    fn apply_draft_changes(&self, mode: WriteMode) {
        // Taken before the queue, so that two threads cannot apply changes out of order.
        let mut entries = self
            .drafts
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut touched: Vec<Slot> = Vec::new();
        loop {
            let next = self
                .drafts
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            let Some(change) = next else {
                break;
            };
            for slot in entries.apply(self, change) {
                if !touched.contains(&slot) {
                    touched.push(slot);
                }
            }
        }
        if mode == WriteMode::Everything {
            touched = entries.drafts.keys().copied().collect();
        }
        for slot in touched {
            let sending = entries
                .drafts
                .get(&slot)
                .is_some_and(|entry| !entry.sending.is_empty());
            if mode == WriteMode::Everything || !sending {
                entries.write(self, slot);
            }
        }
        for event in std::mem::take(&mut entries.events) {
            self.emit(event);
        }
    }
}

/// Ends [`EngineState::begin_send`] from an asynchronous task.
pub(super) async fn end_send(
    state: &Arc<EngineState>,
    send_id: u64,
    conversation_id: ConversationId,
    outcome: SendOutcome,
) {
    let state = Arc::clone(state);
    let task = tokio::task::spawn_blocking(move || {
        state.finish_send(send_id, conversation_id, outcome);
    });
    if let Err(err) = task.await {
        tracing::error!(error = %err, "ending a send panicked");
    }
}

/// Stores every draft before the engine stops. A message that was sent but not saved yet is
/// stored as a draft too.
pub(super) async fn flush_drafts_for_shutdown(state: &Arc<EngineState>) {
    let worker_state = Arc::clone(state);
    let work = move || worker_state.apply_draft_changes(WriteMode::Everything);
    if let Err(err) = tokio::task::spawn_blocking(work).await {
        tracing::error!(error = %err, "storing drafts at shutdown panicked");
    }
}
