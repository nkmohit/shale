use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use shale_core::{
    Attachment, ConversationId, ConversationTree, CoreEvent, Message, MessageId, MessageStatus,
    ToolCallRecord, move_text_to_reasoning,
};
use shale_providers::CoalescedStream;
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::mcp::upsert_tool_call_record;
use super::scheduler::BackgroundTaskKey;
use super::stream_recovery::recover_panicked_stream;
use super::terminal_snapshots::TerminalSnapshots;
use super::tree_cache::reconcile_orphaned_streaming_messages;
use super::unsaved_replies::UnsavedReply;
use super::*;

/// Identifies one streaming run.
///
/// **Continue** starts a second run for the same message, so the message id alone
/// cannot tell whether a registry entry belongs to the run that is cleaning up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamRun(u64);

/// Longest wait after Stop for text that the provider stream still holds.
const STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Returns the next event of a response, or `None` at its end.
///
/// After Stop, the provider stream ends by itself with
/// [`ProviderError::Cancelled`](shale_providers::ProviderError::Cancelled). It is
/// read up to that point, because it first releases text that was still in the
/// coalescing window or waiting for the end of a `</think>` tag.
pub(super) async fn next_stream_event(
    stream: &mut CoalescedStream,
    cancel: &CancellationToken,
) -> Option<<CoalescedStream as futures::Stream>::Item> {
    if !cancel.is_cancelled() {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            item = stream.next() => return item,
        }
    }
    tokio::time::timeout(STOP_DRAIN_TIMEOUT, stream.next())
        .await
        .ok()
        .flatten()
}

/// Live in-memory state for an actively streaming assistant message.
pub(super) struct ActiveStream {
    run: StreamRun,
    message_id: MessageId,
    pub(super) cancel: CancellationToken,
    pub(super) done_tx: watch::Sender<bool>,
    suppress_events: Arc<AtomicBool>,
    persist_lock: Arc<AsyncMutex<()>>,
    content: String,
    reasoning: Option<String>,
    provider_id: Option<shale_core::ProviderKind>,
    model_id: Option<String>,
    fallback_from_model: Option<String>,
    pricing: Option<shale_core::ReplyPricing>,
    tool_calls: Vec<ToolCallRecord>,
    attachments: Vec<Attachment>,
    /// The reply is a paid picture that a second Regenerate must not order again.
    makes_image: bool,
    persisted_content_len: usize,
    persisted_reasoning_len: usize,
}

/// Synchronized state for active conversation streams, recent terminal snapshots, and deletions.
pub(super) struct StreamRegistry {
    pub(super) active: HashMap<ConversationId, ActiveStream>,
    pub(super) last_terminal: TerminalSnapshots,
    pub(super) deleted_conversations: HashSet<ConversationId>,
    /// How often each conversation was deleted, see [`EngineState::deletion_count`].
    deletion_counts: HashMap<ConversationId, u64>,
    /// Replies of deleted conversations whose stream did not stop in time. Their late events
    /// must not reach the conversation, not even after it was imported again.
    abandoned_replies: HashSet<MessageId>,
    next_run: u64,
    /// Finished replies that could not be written to SQLite yet.
    pub(super) unsaved: HashMap<MessageId, UnsavedReply>,
    pub(super) unsaved_retry_running: bool,
    /// Held around every write of an unsaved reply, so that a retry already under way cannot
    /// write the old text over a reply that **Continue** has made longer.
    pub(super) unsaved_write: Arc<Mutex<()>>,
    /// Makes the retry task try before its pause ends.
    pub(super) unsaved_retry: Arc<Notify>,
}

impl StreamRegistry {
    pub(super) fn new() -> Self {
        Self {
            active: HashMap::new(),
            last_terminal: TerminalSnapshots::default(),
            deleted_conversations: HashSet::new(),
            deletion_counts: HashMap::new(),
            abandoned_replies: HashSet::new(),
            next_run: 0,
            unsaved: HashMap::new(),
            unsaved_retry_running: false,
            unsaved_write: Arc::default(),
            unsaved_retry: Arc::new(Notify::new()),
        }
    }

    /// Overlays the live (or just finished) stream message onto a possibly older snapshot.
    fn overlay_onto_tree(&self, conversation_id: ConversationId, tree: &mut ConversationTree) {
        if let Some(active) = self.active.get(&conversation_id)
            && let Some(msg) = tree.get_mut(active.message_id)
        {
            msg.content.clone_from(&active.content);
            msg.reasoning.clone_from(&active.reasoning);
            msg.provider_id = active.provider_id;
            msg.model_id.clone_from(&active.model_id);
            msg.fallback_from_model
                .clone_from(&active.fallback_from_model);
            msg.pricing = active.pricing;
            msg.tool_calls.clone_from(&active.tool_calls);
            msg.attachments.clone_from(&active.attachments);
            msg.status = MessageStatus::Streaming;
        } else if let Some(term) = self.last_terminal.get(&conversation_id)
            && let Some(msg) = tree.get_mut(term.message.id)
            && msg.status.is_in_progress()
        {
            msg.content.clone_from(&term.message.content);
            msg.reasoning.clone_from(&term.message.reasoning);
            msg.reasoning_origin
                .clone_from(&term.message.reasoning_origin);
            msg.provider_id = term.message.provider_id;
            msg.model_id.clone_from(&term.message.model_id);
            msg.fallback_from_model
                .clone_from(&term.message.fallback_from_model);
            msg.tool_calls.clone_from(&term.message.tool_calls);
            msg.citations.clone_from(&term.message.citations);
            msg.attachments.clone_from(&term.message.attachments);
            msg.usage = term.message.usage;
            msg.latency = term.message.latency;
            msg.pricing = term.message.pricing;
            msg.status = term.message.status.clone();
            // After a panic the finished copy can lack a record that is already saved.
            if term.message.outside_origins.is_some() {
                msg.outside_origins
                    .clone_from(&term.message.outside_origins);
            }
        }
        self.overlay_unsaved(conversation_id, tree);
    }
}

/// RAII cleanup guard ensuring every spawned stream task always clears its active
/// registry entry and notifies any waiting mutation/delete drainer even on early exit.
pub(super) struct ActiveStreamGuard {
    pub(super) state: Arc<EngineState>,
    pub(super) conversation_id: ConversationId,
    pub(super) run: StreamRun,
    pub(super) done_tx: watch::Sender<bool>,
    /// The message as it was when streaming began, used to rebuild it after a panic.
    pub(super) initial_message: Message,
    pub(super) suppress_events: Arc<AtomicBool>,
    pub(super) persist_lock: Arc<AsyncMutex<()>>,
}

impl ActiveStreamGuard {
    /// Settles the message after a panic, unless it was already finished.
    ///
    /// Without this the message would stay in its streaming state until restart.
    /// The registry entry is kept until then so that a follow-up command still
    /// waits for this message to settle.
    fn finish_after_panic(&self, runtime: &tokio::runtime::Handle) {
        let state = Arc::clone(&self.state);
        let run = self.run;
        let mut message = self.initial_message.clone();
        let was_live = state.copy_active_stream_into(&mut message);
        let suppress_events = Arc::clone(&self.suppress_events);
        let persist_lock = Arc::clone(&self.persist_lock);
        let done_tx = self.done_tx.clone();
        runtime.spawn(async move {
            recover_panicked_stream(
                &state,
                &mut message,
                was_live,
                &suppress_events,
                &persist_lock,
            )
            .await;
            state.remove_active_stream(message.conversation_id, run);
            // The panic may have hit after a failed save, before the turn asked for retries.
            state.retry_unsaved_reply(message.id);
            let _ = done_tx.send(true);
        });
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            self.finish_after_panic(&runtime);
            return;
        }
        self.state
            .remove_active_stream(self.conversation_id, self.run);
        let _ = self.done_tx.send(true);
    }
}

pub(super) fn dispatch_stop_generation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: Option<MessageId>,
) {
    let cancelled_stream = state.cancel_conversation_stream(conversation_id, message_id);
    state
        .mcp
        .cancel_pending_for_conversation(conversation_id, "generation stopped");

    if cancelled_stream {
        return;
    }

    // Reconcile any orphaned Streaming/Pending rows in SQLite off the command loop.
    let s = Arc::clone(state);
    state.enqueue_conversation_task(conversation_id, async move {
        reconcile_orphaned_streaming_messages(&s, conversation_id, message_id).await;
    });

    // With no reply to stop, Stop applies to the background work of this conversation. This comes
    // after the reconcile step, which would otherwise cancel a turn released by the compaction.
    state.stop_compaction(conversation_id);
    if state.cancel_background_task(BackgroundTaskKey::RegenerateTitle(conversation_id)) {
        state.notify(
            NotificationLevel::Info,
            "Title Regeneration Stopped",
            "Generating a new title was stopped.",
        );
    }
}

impl EngineState {
    pub(super) fn current_terminal_seq(&self) -> u64 {
        self.streams
            .lock()
            .ok()
            .map_or(0, |reg| reg.last_terminal.latest_seq())
    }

    pub(super) fn has_active_stream(&self, conversation_id: ConversationId) -> bool {
        self.streams
            .lock()
            .is_ok_and(|reg| reg.active.contains_key(&conversation_id))
    }

    /// Returns the assistant message currently being streamed into `conversation_id`, if any.
    pub(super) fn active_stream_message_id(
        &self,
        conversation_id: ConversationId,
    ) -> Option<MessageId> {
        let reg = self.streams.lock().ok()?;
        reg.active
            .get(&conversation_id)
            .map(|active| active.message_id)
    }

    /// Final state of a recently finished stream message, if it is still retained.
    pub(super) fn terminal_message(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Option<Message> {
        let reg = self.streams.lock().ok()?;
        if let Some(unsaved) = reg.unsaved_in(conversation_id).find(|m| m.id == message_id) {
            return Some(unsaved.clone());
        }
        let message = &reg.last_terminal.get(&conversation_id)?.message;
        (message.id == message_id && !message.status.is_in_progress()).then(|| message.clone())
    }

    pub(super) fn cancel_conversation_stream(
        &self,
        conversation_id: ConversationId,
        only_msg: Option<MessageId>,
    ) -> bool {
        if let Ok(reg) = self.streams.lock()
            && let Some(active) = reg.active.get(&conversation_id)
            && only_msg.is_none_or(|target| target == active.message_id)
        {
            active.cancel.cancel();
            return true;
        }
        false
    }

    pub(super) async fn cancel_and_drain_conversation_stream(
        &self,
        conversation_id: ConversationId,
        only_msg: Option<MessageId>,
        mark_deleted: bool,
        cancel_reason: &str,
    ) {
        let waiter = {
            let Ok(mut reg) = self.streams.lock() else {
                return;
            };
            if mark_deleted {
                reg.deleted_conversations.insert(conversation_id);
                *reg.deletion_counts.entry(conversation_id).or_insert(0) += 1;
                reg.last_terminal.remove(&conversation_id);
            }
            match reg.active.get(&conversation_id) {
                Some(active) if only_msg.is_none_or(|target| target == active.message_id) => {
                    if mark_deleted {
                        active.suppress_events.store(true, Ordering::SeqCst);
                    }
                    active.cancel.cancel();
                    Some((active.run, active.message_id, active.done_tx.subscribe()))
                }
                _ => None,
            }
        };

        self.mcp
            .cancel_pending_for_conversation(conversation_id, cancel_reason);

        if let Some((run, mid, mut done_rx)) = waiter {
            let drained =
                tokio::time::timeout(STREAM_DRAIN_TIMEOUT, done_rx.wait_for(|&done| done)).await;
            if drained.is_err() {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    message_id = %mid,
                    "timed out waiting for superseded stream to finish draining"
                );
                if mark_deleted && let Ok(mut reg) = self.streams.lock() {
                    reg.abandoned_replies.insert(mid);
                }
                self.remove_active_stream(conversation_id, run);
            }
        }
    }

    /// Number of times the conversation was deleted in this session.
    ///
    /// An import can store a deleted conversation again under the same ID, which clears its
    /// deletion mark. A background task that outlives a deletion therefore compares this
    /// count with the one at its start, so that it does not write to the imported copy.
    pub(super) fn deletion_count(&self, conversation_id: ConversationId) -> u64 {
        self.streams.lock().map_or(0, |reg| {
            reg.deletion_counts
                .get(&conversation_id)
                .copied()
                .unwrap_or(0)
        })
    }

    /// Clears the deletion mark of every conversation that an import has stored again.
    /// Until then the conversation is listed but cannot be opened. Call this before the
    /// new list is emitted.
    ///
    /// Each check runs on the conversation's command lane. A deletion in progress has then
    /// finished, so a row that still exists was stored after it, and
    /// [`CoreEvent::ConversationDeleted`] cannot follow the new list and hide the chat.
    pub(super) async fn clear_deletion_marks_of_stored_conversations(self: &Arc<Self>) {
        let marked: Vec<ConversationId> = self.streams.lock().map_or_else(
            |_| Vec::new(),
            |reg| reg.deleted_conversations.iter().copied().collect(),
        );
        let checks: Vec<_> = marked
            .into_iter()
            .map(|conversation_id| {
                let (done_tx, done_rx) = oneshot::channel();
                let state = Arc::clone(self);
                self.enqueue_conversation_task(conversation_id, async move {
                    let store = Arc::clone(&state.store);
                    let stored = tokio::task::spawn_blocking(move || {
                        store.get_conversation(conversation_id)
                    })
                    .await;
                    match stored {
                        Ok(Ok(_)) => state.clear_conversation_deleted(conversation_id),
                        Ok(Err(shale_store::StoreError::NotFound { .. })) => {}
                        Ok(Err(err)) => state.report_persistence_error(
                            "Failed to check for an imported conversation",
                            err,
                        ),
                        Err(err) => {
                            tracing::error!(error = %err, "imported conversation check panicked");
                        }
                    }
                    let _ = done_tx.send(());
                });
                done_rx
            })
            .collect();
        for check in checks {
            // An error means that the engine is shutting down.
            let _ = check.await;
        }
    }

    /// Makes `message` the conversation's live stream and returns the new run's identity.
    pub(super) fn register_conversation_stream(
        &self,
        conversation_id: ConversationId,
        message: &Message,
        cancel: CancellationToken,
        done_tx: watch::Sender<bool>,
        suppress_events: Arc<AtomicBool>,
        persist_lock: Arc<AsyncMutex<()>>,
    ) -> StreamRun {
        // A poisoned lock holds no entry, so this value never matches one.
        let mut run = StreamRun(0);
        if let Ok(mut reg) = self.streams.lock() {
            reg.next_run += 1;
            run = StreamRun(reg.next_run);
            reg.deleted_conversations.remove(&conversation_id);
            // The snapshot of an earlier run of this message is out of date from here on.
            // Settling the message from it would drop the text that this run adds.
            if reg
                .last_terminal
                .get(&conversation_id)
                .is_some_and(|earlier| earlier.message.id == message.id)
            {
                reg.last_terminal.remove(&conversation_id);
            }
            reg.abandoned_replies.remove(&message.id);
            let entry = ActiveStream {
                run,
                message_id: message.id,
                cancel,
                done_tx,
                suppress_events,
                persist_lock,
                // A resumed reply starts with text that is already stored.
                content: message.content.clone(),
                reasoning: message.reasoning.clone(),
                provider_id: message.provider_id,
                model_id: message.model_id.clone(),
                fallback_from_model: message.fallback_from_model.clone(),
                pricing: message.pricing,
                tool_calls: message.tool_calls.clone(),
                attachments: message.attachments.clone(),
                makes_image: false,
                persisted_content_len: message.content.len(),
                persisted_reasoning_len: message.reasoning.as_deref().map_or(0, str::len),
            };
            if let Some(prev) = reg.active.insert(conversation_id, entry) {
                prev.cancel.cancel();
            }
        }
        run
    }

    /// Marks a registered stream as one that generates a picture.
    pub(super) fn mark_stream_makes_image(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) {
        if let Ok(mut reg) = self.streams.lock()
            && let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            active.makes_image = true;
        }
    }

    /// Returns `true` while a picture is being generated in this conversation and the user
    /// has not stopped it.
    pub(super) fn is_generating_image(&self, conversation_id: ConversationId) -> bool {
        self.streams.lock().is_ok_and(|reg| {
            reg.active
                .get(&conversation_id)
                .is_some_and(|active| active.makes_image && !active.cancel.is_cancelled())
        })
    }

    /// Overwrites `message` with the content streamed for it so far.
    ///
    /// Returns `false` and leaves `message` alone if its stream is not registered
    /// any more, so the caller cannot mistake an outdated copy for the live text.
    fn copy_active_stream_into(&self, message: &mut Message) -> bool {
        if let Ok(reg) = self.streams.lock()
            && let Some(active) = reg.active.get(&message.conversation_id)
            && active.message_id == message.id
        {
            message.content.clone_from(&active.content);
            message.reasoning.clone_from(&active.reasoning);
            message.provider_id = active.provider_id;
            message.model_id.clone_from(&active.model_id);
            message
                .fallback_from_model
                .clone_from(&active.fallback_from_model);
            message.pricing = active.pricing;
            message.tool_calls.clone_from(&active.tool_calls);
            message.attachments.clone_from(&active.attachments);
            return true;
        }
        false
    }

    pub(super) fn is_message_streaming(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> bool {
        self.streams.lock().is_ok_and(|reg| {
            reg.active
                .get(&conversation_id)
                .is_some_and(|active| active.message_id == message_id)
        })
    }

    /// Clears the entry of `run`. Does nothing if another run has taken its place.
    pub(super) fn remove_active_stream(&self, conversation_id: ConversationId, run: StreamRun) {
        if let Ok(mut reg) = self.streams.lock()
            && matches!(reg.active.get(&conversation_id), Some(active) if active.run == run)
        {
            reg.active.remove(&conversation_id);
        }
    }

    /// Records that a live stream switched to a fallback provider/model and notifies the UI.
    pub(super) fn record_stream_fallback_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        provider_id: shale_core::ProviderKind,
        model_id: String,
        fallback_from_model: String,
        pricing: Option<shale_core::ReplyPricing>,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id)
            || reg.abandoned_replies.contains(&message_id)
        {
            return false;
        }
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            active.provider_id = Some(provider_id);
            active.model_id = Some(model_id.clone());
            active.fallback_from_model = Some(fallback_from_model.clone());
            active.pricing = pricing;
        }
        self.emit(CoreEvent::StreamFallback {
            conversation_id,
            message_id,
            provider_id,
            model_id,
            fallback_from_model,
            pricing,
        });
        true
    }

    pub(super) fn record_stream_delta_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        text_delta: String,
        reasoning_delta: Option<String>,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id)
            || reg.abandoned_replies.contains(&message_id)
        {
            return false;
        }
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            if !text_delta.is_empty() {
                active.content.push_str(&text_delta);
            }
            if let Some(ref r) = reasoning_delta
                && !r.is_empty()
            {
                active.reasoning.get_or_insert_with(String::new).push_str(r);
            }
        }
        self.emit(CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            reasoning_delta,
        });
        true
    }

    /// Moves live text from `content_start` on to the reasoning and tells the UI.
    ///
    /// Returns `true` if storage already holds some of that text, so the caller
    /// must rewrite the stored message. The caller holds the stream's persist lock.
    pub(super) fn move_stream_text_to_reasoning_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_start: usize,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id) {
            return false;
        }
        let mut must_rewrite = false;
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            move_text_to_reasoning(&mut active.content, &mut active.reasoning, content_start);
            must_rewrite = active.persisted_content_len > content_start;
            if must_rewrite {
                active.persisted_content_len = active.content.len();
                active.persisted_reasoning_len = active.reasoning.as_deref().map_or(0, str::len);
            }
        }
        self.emit(CoreEvent::StreamTextWasReasoning {
            conversation_id,
            message_id,
            content_start,
        });
        must_rewrite
    }

    /// Records a generated image on the live stream and forwards it to the UI.
    pub(super) fn record_stream_image_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        attachment: Box<Attachment>,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id) {
            return false;
        }
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            active.attachments.push((*attachment).clone());
        }
        self.emit(CoreEvent::MessageAttachmentAdded {
            conversation_id,
            message_id,
            attachment,
        });
        true
    }

    pub(super) fn record_tool_call_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call: ToolCallRecord,
        is_approval_request: bool,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id)
            || reg.abandoned_replies.contains(&message_id)
        {
            return false;
        }
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            upsert_tool_call_record(&mut active.tool_calls, tool_call.clone());
        }
        if is_approval_request {
            self.emit(CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            });
        } else {
            self.emit(CoreEvent::ToolCallUpdated {
                conversation_id,
                message_id,
                tool_call,
            });
        }
        true
    }

    pub(super) fn active_tool_call(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: shale_core::ToolCallId,
    ) -> Option<ToolCallRecord> {
        let reg = self.streams.lock().ok()?;
        if reg.deleted_conversations.contains(&conversation_id)
            || reg.abandoned_replies.contains(&message_id)
        {
            return None;
        }
        let active = reg.active.get(&conversation_id)?;
        if active.message_id != message_id || active.suppress_events.load(Ordering::SeqCst) {
            return None;
        }
        active
            .tool_calls
            .iter()
            .find(|tc| tc.id == tool_call_id)
            .cloned()
    }

    pub(super) fn stream_persisted_lengths(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Option<(usize, usize)> {
        let reg = self.streams.lock().ok()?;
        if reg.deleted_conversations.contains(&conversation_id) {
            return None;
        }
        let active = reg.active.get(&conversation_id)?;
        if active.message_id != message_id || active.suppress_events.load(Ordering::SeqCst) {
            return None;
        }
        Some((active.persisted_content_len, active.persisted_reasoning_len))
    }

    pub(super) fn mark_stream_persisted(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_len: usize,
        reasoning_len: usize,
    ) {
        if let Ok(mut reg) = self.streams.lock()
            && let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            active.persisted_content_len = active.persisted_content_len.max(content_len);
            active.persisted_reasoning_len = active.persisted_reasoning_len.max(reasoning_len);
        }
    }

    pub(super) async fn flush_dirty_active_streams(self: &Arc<Self>) {
        let candidates: Vec<(ConversationId, MessageId, Arc<AsyncMutex<()>>)> = {
            let Ok(reg) = self.streams.lock() else {
                return;
            };
            reg.active
                .iter()
                .filter_map(|(&cid, active)| {
                    if reg.deleted_conversations.contains(&cid)
                        || active.suppress_events.load(Ordering::SeqCst)
                    {
                        return None;
                    }
                    let reasoning_len = active.reasoning.as_deref().map_or(0, str::len);
                    let dirty = active.content.len() != active.persisted_content_len
                        || reasoning_len != active.persisted_reasoning_len;
                    dirty.then(|| (cid, active.message_id, Arc::clone(&active.persist_lock)))
                })
                .collect()
        };

        for (cid, mid, persist_lock) in candidates {
            let _persist_guard = persist_lock.lock().await;
            let delta = {
                let Ok(reg) = self.streams.lock() else {
                    return;
                };
                if reg.deleted_conversations.contains(&cid) {
                    continue;
                }
                reg.active.get(&cid).and_then(|active| {
                    if active.message_id != mid || active.suppress_events.load(Ordering::SeqCst) {
                        return None;
                    }
                    let content_len = active.content.len();
                    let reasoning_len = active.reasoning.as_deref().map_or(0, str::len);
                    if content_len <= active.persisted_content_len
                        && reasoning_len <= active.persisted_reasoning_len
                    {
                        return None;
                    }
                    let content_delta = active
                        .content
                        .get(active.persisted_content_len..)
                        .unwrap_or_default()
                        .to_owned();
                    let reasoning_delta = active
                        .reasoning
                        .as_deref()
                        .and_then(|r| r.get(active.persisted_reasoning_len..))
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    Some((content_delta, reasoning_delta, content_len, reasoning_len))
                })
            };

            let Some((content_delta, reasoning_delta, content_len, reasoning_len)) = delta else {
                continue;
            };

            let store = Arc::clone(&self.store);
            match tokio::task::spawn_blocking(move || {
                store.append_message_content(mid, &content_delta, reasoning_delta.as_deref())?;
                Ok::<_, shale_store::StoreError>((content_delta, reasoning_delta))
            })
            .await
            {
                Ok(Ok((content_delta, reasoning_delta))) => {
                    self.mark_stream_persisted(cid, mid, content_len, reasoning_len);
                    self.append_cached_message_content(
                        cid,
                        mid,
                        &content_delta,
                        reasoning_delta.as_deref(),
                    );
                }
                Ok(Err(shale_store::StoreError::NotFound { .. }))
                    if self.is_conversation_deleted(cid) => {}
                Ok(Err(err)) => {
                    self.report_persistence_error("Failed to flush buffered stream tokens", err);
                }
                Err(err) => {
                    self.report_persistence_error("Stream buffer flush task failed", err);
                }
            }
        }
    }

    pub(super) fn overlay_live_stream_onto_tree(
        &self,
        conversation_id: ConversationId,
        tree: &mut ConversationTree,
    ) {
        let Ok(reg) = self.streams.lock() else {
            return;
        };
        reg.overlay_onto_tree(conversation_id, tree);
    }

    /// Emits a tree whose viewed branch was just changed, with live stream content overlaid.
    ///
    /// The stream may still be running, so (as in
    /// [`Self::overlay_and_emit_selected_conversation`]) the snapshot is built and emitted under
    /// the registry lock: a delta is either contained in it or delivered after it, never both.
    pub(super) fn overlay_and_emit_activated_branch(
        &self,
        conversation_id: ConversationId,
        mut tree: ConversationTree,
    ) {
        let Ok(reg) = self.streams.lock() else {
            return;
        };
        if reg.deleted_conversations.contains(&conversation_id) {
            return;
        }
        reg.overlay_onto_tree(conversation_id, &mut tree);
        self.emit(CoreEvent::ConversationUpdated {
            conversation: tree.conversation().clone(),
        });
        self.emit(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
    }

    /// Returns the lock serializing SQLite writes of the conversation's live stream, if any.
    pub(super) fn active_stream_persist_lock(
        &self,
        conversation_id: ConversationId,
    ) -> Option<Arc<AsyncMutex<()>>> {
        let reg = self.streams.lock().ok()?;
        reg.active
            .get(&conversation_id)
            .map(|active| Arc::clone(&active.persist_lock))
    }

    pub(super) fn overlay_and_emit_selected_conversation(
        &self,
        mut tree: ConversationTree,
        conversation_id: ConversationId,
        selection: SelectionToken,
        pre_load_terminal_seq: u64,
    ) {
        let Ok(reg) = self.streams.lock() else {
            return;
        };
        if !self.is_current_selection(selection) {
            return;
        }
        if reg.deleted_conversations.contains(&conversation_id) {
            // A delete started while the chat was loading. It may still fail and then
            // sends no event, so end the window's wait here.
            self.emit(CoreEvent::ConversationLoadFailed {
                window_id: selection.window_id,
                conversation_id,
            });
            self.notify(
                NotificationLevel::Warning,
                "Load Failed",
                "Could not load conversation: it is marked as deleted.",
            );
            return;
        }
        if let Some(active) = reg.active.get(&conversation_id)
            && let Some(msg) = tree.get_mut(active.message_id)
        {
            msg.content.clone_from(&active.content);
            msg.reasoning.clone_from(&active.reasoning);
            msg.provider_id = active.provider_id;
            msg.model_id.clone_from(&active.model_id);
            msg.fallback_from_model
                .clone_from(&active.fallback_from_model);
            msg.pricing = active.pricing;
            msg.tool_calls.clone_from(&active.tool_calls);
            msg.attachments.clone_from(&active.attachments);
            msg.status = MessageStatus::Streaming;
        } else if let Some(term) = reg.last_terminal.get(&conversation_id)
            && (term.seq > pre_load_terminal_seq
                || tree
                    .get(term.message.id)
                    .is_some_and(|m| m.status.is_in_progress()))
            && let Some(msg) = tree.get_mut(term.message.id)
        {
            msg.content.clone_from(&term.message.content);
            msg.reasoning.clone_from(&term.message.reasoning);
            msg.reasoning_origin
                .clone_from(&term.message.reasoning_origin);
            msg.provider_id = term.message.provider_id;
            msg.model_id.clone_from(&term.message.model_id);
            msg.fallback_from_model
                .clone_from(&term.message.fallback_from_model);
            msg.tool_calls.clone_from(&term.message.tool_calls);
            msg.citations.clone_from(&term.message.citations);
            msg.attachments.clone_from(&term.message.attachments);
            msg.usage = term.message.usage;
            msg.latency = term.message.latency;
            msg.pricing = term.message.pricing;
            msg.status = term.message.status.clone();
            // After a panic the finished copy can lack a record that is already saved.
            if term.message.outside_origins.is_some() {
                msg.outside_origins
                    .clone_from(&term.message.outside_origins);
            }
        }
        reg.overlay_unsaved(conversation_id, &mut tree);

        // Emit while holding the stream registry lock so no StreamDelta or StreamFinished
        // can interleave out-of-order with the overlaid snapshot.
        self.emit(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        // A window opened after the failed save has not heard of it yet.
        for unsaved in reg.unsaved_in(conversation_id) {
            self.emit(CoreEvent::ReplySaveStateChanged {
                conversation_id,
                message_id: unsaved.id,
                saved: false,
            });
        }
    }

    pub(super) fn finalize_stream_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        suppress_events: &AtomicBool,
        terminal_snapshot: &Message,
        event: CoreEvent,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        let is_suppressed = suppress_events.load(Ordering::SeqCst)
            || reg.deleted_conversations.contains(&conversation_id);
        if is_suppressed {
            if matches!(reg.active.get(&conversation_id), Some(active) if active.message_id == message_id)
            {
                reg.active.remove(&conversation_id);
            }
            return false;
        }
        // Update the cached message before removing `reg.active` and emitting the terminal
        // event so immediate follow-up commands (Send/Edit/Regenerate/Switch) cannot see
        // `reg.active` empty while reading a stale `Streaming` snapshot from `tree_cache`.
        // Lock order is strictly `streams` -> `tree_cache`.
        self.update_cached_message(conversation_id, terminal_snapshot);
        if matches!(reg.active.get(&conversation_id), Some(active) if active.message_id == message_id)
        {
            reg.active.remove(&conversation_id);
        }
        reg.last_terminal
            .record(conversation_id, terminal_snapshot.clone());
        self.emit(event);
        if reg.unsaved.contains_key(&message_id) {
            self.emit(CoreEvent::ReplySaveStateChanged {
                conversation_id,
                message_id,
                saved: false,
            });
        }
        true
    }
}
