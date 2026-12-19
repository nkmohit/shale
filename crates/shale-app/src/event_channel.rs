//! Bounded, delta-coalescing [`CoreEvent`] delivery channel between
//! [`crate::ShaleEngine`] and the GPUI foreground event loop.
//!
//! High-frequency streaming deltas (`StreamDelta`, `ArenaDelta`, `QuickAskDelta`)
//! coalesce in-place per active stream key rather than queuing one heap entry
//! per token when the UI thread stalls (e.g., window minimized, OS sleep, or
//! heavy layout). Both queue length and buffered delta bytes are strictly
//! bounded, while critical/terminal lifecycle events (`StreamFinished`,
//! `StreamError`, `ArenaColumnFinished`, `QuickAskCompleted`, `QuickAskError`,
//! `ToolApprovalRequested`, etc.) are prioritized over deltas and normal
//! notifications so they are never dropped under streaming backpressure.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use shale_core::{ArenaSessionId, ConversationId, CoreEvent, MessageId};
use tokio::sync::mpsc;

/// Default bounded capacity for queued [`CoreEvent`] entries before
/// priority-based shedding kicks in.
pub const CORE_EVENT_QUEUE_CAPACITY: usize = 2048;

/// Maximum pending UTF-8 bytes coalesced into a single queued streaming delta
/// (`StreamDelta`, `ArenaDelta`, or `QuickAskDelta`) while the UI consumer is
/// stalled.
pub const MAX_COALESCED_DELTA_BYTES: usize = 1024 * 1024;

/// Maximum total pending delta bytes buffered across all active streams in a
/// single [`CoreEventReceiver`] queue.
pub const MAX_TOTAL_COALESCED_DELTA_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DeltaKey {
    Stream {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    Arena {
        session_id: ArenaSessionId,
        column_index: usize,
    },
    QuickAsk {
        request_id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EventPriority {
    /// High-frequency streaming token deltas (`StreamDelta`, `ArenaDelta`, `QuickAskDelta`).
    Delta,
    /// Normal UI updates (notifications, search hits, metadata/cost refreshes).
    Normal,
    /// Critical state updates (conversation tree loads, message additions, provider/MCP snapshots).
    CriticalState,
    /// Terminal lifecycle & interactive-blocking events (`StreamFinished`, `StreamError`,
    /// `ArenaColumnFinished`, `QuickAskCompleted`, `QuickAskError`, `ToolApprovalRequested`,
    /// `ToolCallUpdated`). Guaranteed never to be dropped under delta/normal backpressure.
    TerminalLifecycle,
}

struct QueueSlot {
    seq: u64,
    event: CoreEvent,
    delta_key: Option<DeltaKey>,
    delta_bytes: usize,
    priority: EventPriority,
}

struct CoreEventQueueInner {
    capacity: usize,
    max_coalesced_delta_bytes: usize,
    max_total_delta_bytes: usize,
    next_seq: u64,
    queue: VecDeque<QueueSlot>,
    pending_deltas: HashMap<DeltaKey, u64>,
    total_delta_bytes: usize,
    coalesced_count: u64,
    dropped_count: u64,
    receiver_closed: bool,
}

impl CoreEventQueueInner {
    fn new(
        capacity: usize,
        max_coalesced_delta_bytes: usize,
        max_total_delta_bytes: usize,
    ) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            max_coalesced_delta_bytes: max_coalesced_delta_bytes.max(1),
            max_total_delta_bytes: max_total_delta_bytes.max(max_coalesced_delta_bytes.max(1)),
            next_seq: 0,
            queue: VecDeque::with_capacity(capacity.min(64)),
            pending_deltas: HashMap::new(),
            total_delta_bytes: 0,
            coalesced_count: 0,
            dropped_count: 0,
            receiver_closed: false,
        }
    }

    fn hard_capacity(&self) -> usize {
        self.capacity.saturating_mul(2)
    }

    fn push(&mut self, event: CoreEvent) -> bool {
        if self.receiver_closed {
            return false;
        }

        if let Some(key) = delta_key(&event) {
            return self.push_delta(key, event);
        }

        self.invalidate_delta_barriers(&event);
        let priority = event_priority(&event);

        if self.queue.len() >= self.capacity {
            match priority {
                EventPriority::Delta => unreachable!("handled by push_delta"),
                EventPriority::Normal => {
                    if !self.evict_oldest_with_priority(EventPriority::Delta)
                        && !self.evict_oldest_with_priority(EventPriority::Normal)
                    {
                        self.record_drop();
                        return true;
                    }
                }
                EventPriority::CriticalState => {
                    if !self.evict_oldest_with_priority(EventPriority::Delta)
                        && !self.evict_oldest_with_priority(EventPriority::Normal)
                        && self.queue.len() >= self.hard_capacity()
                        && !self.evict_oldest_with_priority(EventPriority::CriticalState)
                    {
                        self.record_drop();
                        return true;
                    }
                }
                EventPriority::TerminalLifecycle => {
                    if !self.evict_oldest_with_priority(EventPriority::Delta)
                        && !self.evict_oldest_with_priority(EventPriority::Normal)
                        && self.queue.len() >= self.hard_capacity()
                        && !self.evict_oldest_with_priority(EventPriority::CriticalState)
                    {
                        // Extreme synthetic saturation: every slot in both base and
                        // critical headroom is already a TerminalLifecycle event.
                        // Evict oldest to preserve hard memory bound while retaining
                        // the newest terminal state.
                        if self.remove_at(0).is_some() {
                            self.record_drop();
                        }
                    }
                }
            }
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.queue.push_back(QueueSlot {
            seq,
            event,
            delta_key: None,
            delta_bytes: 0,
            priority,
        });
        true
    }

    fn push_delta(&mut self, key: DeltaKey, event: CoreEvent) -> bool {
        let incoming_bytes = delta_payload_bytes(&event);

        if let Some(&existing_seq) = self.pending_deltas.get(&key)
            && let Ok(idx) = self
                .queue
                .binary_search_by_key(&existing_seq, |slot| slot.seq)
        {
            let within_per_stream = self.queue[idx].delta_bytes.saturating_add(incoming_bytes)
                <= self.max_coalesced_delta_bytes;
            let within_total =
                self.total_delta_bytes.saturating_add(incoming_bytes) <= self.max_total_delta_bytes;

            if within_per_stream && within_total {
                merge_delta(&mut self.queue[idx].event, event);
                self.queue[idx].delta_bytes =
                    self.queue[idx].delta_bytes.saturating_add(incoming_bytes);
                self.total_delta_bytes = self.total_delta_bytes.saturating_add(incoming_bytes);
                self.coalesced_count = self.coalesced_count.saturating_add(1);
            } else {
                self.record_drop();
            }
            return true;
        }

        // New delta slot: enforce both queue capacity and pending delta byte cap
        // without ever evicting non-delta lifecycle events.
        if self.queue.len() >= self.capacity
            || incoming_bytes > self.max_coalesced_delta_bytes
            || self.total_delta_bytes.saturating_add(incoming_bytes) > self.max_total_delta_bytes
        {
            self.record_drop();
            return true;
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.queue.push_back(QueueSlot {
            seq,
            event,
            delta_key: Some(key),
            delta_bytes: incoming_bytes,
            priority: EventPriority::Delta,
        });
        self.pending_deltas.insert(key, seq);
        self.total_delta_bytes = self.total_delta_bytes.saturating_add(incoming_bytes);
        true
    }

    fn invalidate_delta_barriers(&mut self, event: &CoreEvent) {
        match event {
            CoreEvent::ConversationLoaded { tree } => {
                let cid = tree.conversation().id;
                self.pending_deltas.retain(|k, _| {
                    !matches!(k, DeltaKey::Stream { conversation_id, .. } if *conversation_id == cid)
                });
            }
            CoreEvent::ConversationDeleted { conversation_id } => {
                let cid = *conversation_id;
                self.pending_deltas.retain(|k, _| {
                    !matches!(k, DeltaKey::Stream { conversation_id, .. } if *conversation_id == cid)
                });
            }
            CoreEvent::MessageAdded {
                conversation_id,
                message,
            } => {
                self.pending_deltas.remove(&DeltaKey::Stream {
                    conversation_id: *conversation_id,
                    message_id: message.id,
                });
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                ..
            }
            | CoreEvent::StreamError {
                conversation_id,
                message_id,
                ..
            }
            | CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                ..
            }
            | CoreEvent::ToolCallUpdated {
                conversation_id,
                message_id,
                ..
            } => {
                self.pending_deltas.remove(&DeltaKey::Stream {
                    conversation_id: *conversation_id,
                    message_id: *message_id,
                });
            }
            CoreEvent::ArenaStarted { session } => {
                let sid = session.id;
                self.pending_deltas.retain(
                    |k, _| !matches!(k, DeltaKey::Arena { session_id, .. } if *session_id == sid),
                );
            }
            CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                ..
            }
            | CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
            } => {
                self.pending_deltas.remove(&DeltaKey::Arena {
                    session_id: *session_id,
                    column_index: *column_index,
                });
            }
            CoreEvent::QuickAskCompleted { request_id, .. }
            | CoreEvent::QuickAskError { request_id, .. } => {
                self.pending_deltas.remove(&DeltaKey::QuickAsk {
                    request_id: *request_id,
                });
            }
            _ => {}
        }
    }

    fn evict_oldest_with_priority(&mut self, target: EventPriority) -> bool {
        let Some(idx) = self.queue.iter().position(|slot| slot.priority == target) else {
            return false;
        };
        if self.remove_at(idx).is_some() {
            self.record_drop();
            true
        } else {
            false
        }
    }

    fn remove_at(&mut self, idx: usize) -> Option<QueueSlot> {
        let slot = self.queue.remove(idx)?;
        if let Some(key) = slot.delta_key {
            if self.pending_deltas.get(&key) == Some(&slot.seq) {
                self.pending_deltas.remove(&key);
            }
            self.total_delta_bytes = self.total_delta_bytes.saturating_sub(slot.delta_bytes);
        }
        Some(slot)
    }

    fn pop_front(&mut self) -> Option<CoreEvent> {
        let slot = self.queue.pop_front()?;
        if let Some(key) = slot.delta_key {
            if self.pending_deltas.get(&key) == Some(&slot.seq) {
                self.pending_deltas.remove(&key);
            }
            self.total_delta_bytes = self.total_delta_bytes.saturating_sub(slot.delta_bytes);
        }
        Some(slot.event)
    }

    fn record_drop(&mut self) {
        self.dropped_count = self.dropped_count.saturating_add(1);
        if self.dropped_count == 1 || self.dropped_count.is_multiple_of(1000) {
            tracing::warn!(
                dropped = self.dropped_count,
                queued = self.queue.len(),
                pending_delta_bytes = self.total_delta_bytes,
                "CoreEvent queue shed non-critical/overflow delta event under backpressure"
            );
        }
    }
}

fn delta_key(event: &CoreEvent) -> Option<DeltaKey> {
    match event {
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            ..
        } => Some(DeltaKey::Stream {
            conversation_id: *conversation_id,
            message_id: *message_id,
        }),
        CoreEvent::ArenaDelta {
            session_id,
            column_index,
            ..
        } => Some(DeltaKey::Arena {
            session_id: *session_id,
            column_index: *column_index,
        }),
        CoreEvent::QuickAskDelta { request_id, .. } => Some(DeltaKey::QuickAsk {
            request_id: *request_id,
        }),
        _ => None,
    }
}

fn delta_payload_bytes(event: &CoreEvent) -> usize {
    match event {
        CoreEvent::StreamDelta {
            text_delta,
            reasoning_delta,
            ..
        }
        | CoreEvent::ArenaDelta {
            text_delta,
            reasoning_delta,
            ..
        }
        | CoreEvent::QuickAskDelta {
            text_delta,
            reasoning_delta,
            ..
        } => text_delta.len() + reasoning_delta.as_deref().map_or(0, str::len),
        _ => 0,
    }
}

fn merge_delta(existing: &mut CoreEvent, incoming: CoreEvent) {
    match (existing, incoming) {
        (
            CoreEvent::StreamDelta {
                text_delta: dst_text,
                reasoning_delta: dst_reasoning,
                ..
            },
            CoreEvent::StreamDelta {
                text_delta: src_text,
                reasoning_delta: src_reasoning,
                ..
            },
        )
        | (
            CoreEvent::ArenaDelta {
                text_delta: dst_text,
                reasoning_delta: dst_reasoning,
                ..
            },
            CoreEvent::ArenaDelta {
                text_delta: src_text,
                reasoning_delta: src_reasoning,
                ..
            },
        )
        | (
            CoreEvent::QuickAskDelta {
                text_delta: dst_text,
                reasoning_delta: dst_reasoning,
                ..
            },
            CoreEvent::QuickAskDelta {
                text_delta: src_text,
                reasoning_delta: src_reasoning,
                ..
            },
        ) => {
            if !src_text.is_empty() {
                dst_text.push_str(&src_text);
            }
            if let Some(src_r) = src_reasoning
                && !src_r.is_empty()
            {
                dst_reasoning
                    .get_or_insert_with(String::new)
                    .push_str(&src_r);
            }
        }
        _ => {}
    }
}

fn event_priority(event: &CoreEvent) -> EventPriority {
    match event {
        CoreEvent::StreamDelta { .. }
        | CoreEvent::ArenaDelta { .. }
        | CoreEvent::QuickAskDelta { .. } => EventPriority::Delta,
        CoreEvent::StreamFinished { .. }
        | CoreEvent::StreamError { .. }
        | CoreEvent::ArenaStarted { .. }
        | CoreEvent::ArenaColumnFinished { .. }
        | CoreEvent::ArenaWinnerPicked { .. }
        | CoreEvent::QuickAskCompleted { .. }
        | CoreEvent::QuickAskError { .. }
        | CoreEvent::QuickAskTriggered
        | CoreEvent::ToolApprovalRequested { .. }
        | CoreEvent::ToolCallUpdated { .. }
        | CoreEvent::BranchCompacted { .. }
        | CoreEvent::BranchCompactionFailed { .. }
        | CoreEvent::ImportCompleted { .. }
        | CoreEvent::ContextAttachmentReady { .. }
        | CoreEvent::ContextAttachmentFailed { .. }
        | CoreEvent::KnowledgeFolderIndexed { .. }
        | CoreEvent::UpdateCheckCompleted { .. } => EventPriority::TerminalLifecycle,
        CoreEvent::ConversationsLoaded { .. }
        | CoreEvent::ConversationLoaded { .. }
        | CoreEvent::ConversationDeleted { .. }
        | CoreEvent::MessageAdded { .. }
        | CoreEvent::ProvidersUpdated { .. }
        | CoreEvent::McpServersUpdated { .. }
        | CoreEvent::PreferencesLoaded { .. }
        | CoreEvent::SecretStoreStatusChanged { .. }
        | CoreEvent::BudgetThresholdCrossed { .. } => EventPriority::CriticalState,
        CoreEvent::ConversationUpdated { .. }
        | CoreEvent::ConversationSummaryUpdated { .. }
        | CoreEvent::SearchResults { .. }
        | CoreEvent::ModelsUpdated { .. }
        | CoreEvent::PresetsUpdated { .. }
        | CoreEvent::PromptTemplatesUpdated { .. }
        | CoreEvent::KnowledgeFoldersUpdated { .. }
        | CoreEvent::KnowledgeCitationsLoaded { .. }
        | CoreEvent::KnowledgePreviewResults { .. }
        | CoreEvent::IndexedFilesLoaded { .. }
        | CoreEvent::GlobalHotkeyStatusUpdated { .. }
        | CoreEvent::LocalRuntimesDiscovered { .. }
        | CoreEvent::ExternalConfigImported { .. }
        | CoreEvent::CostSummaryUpdated { .. }
        | CoreEvent::ThemesImported { .. }
        | CoreEvent::Notification { .. } => EventPriority::Normal,
    }
}

/// Non-blocking sender half of the bounded, delta-coalescing [`CoreEvent`] channel.
#[derive(Clone)]
pub(crate) struct CoreEventSender {
    inner: Arc<Mutex<CoreEventQueueInner>>,
    wake_tx: mpsc::Sender<()>,
}

impl CoreEventSender {
    /// Enqueues or coalesces `event` without blocking.
    ///
    /// Returns `false` if the receiver has already been dropped.
    pub(crate) fn send(&self, event: CoreEvent) -> bool {
        if self.wake_tx.is_closed() {
            return false;
        }
        let accepted = {
            let Ok(mut inner) = self.inner.lock() else {
                return false;
            };
            inner.push(event)
        };
        if accepted {
            // Bounded capacity-1 wakeup doorbell: `Full` means a wakeup is already queued.
            let _ = self.wake_tx.try_send(());
        }
        accepted
    }

    /// Returns `true` if the paired [`CoreEventReceiver`] has been dropped.
    pub(crate) fn is_closed(&self) -> bool {
        self.wake_tx.is_closed()
    }
}

/// Receiver half of the bounded, delta-coalescing [`CoreEvent`] channel
/// returned by [`crate::ShaleEngine::spawn_on`] and
/// [`crate::ShaleEngine::spawn_dedicated`].
pub struct CoreEventReceiver {
    inner: Arc<Mutex<CoreEventQueueInner>>,
    wake_rx: mpsc::Receiver<()>,
}

impl CoreEventReceiver {
    fn pop_next(&self) -> Option<CoreEvent> {
        let Ok(mut inner) = self.inner.lock() else {
            return None;
        };
        inner.pop_front()
    }

    /// Receives the next [`CoreEvent`], waiting asynchronously when the queue is
    /// empty. Returns `None` once all senders have dropped and the queue is drained.
    ///
    /// This method is cancel-safe for use inside `tokio::select!`.
    pub async fn recv(&mut self) -> Option<CoreEvent> {
        loop {
            if let Some(event) = self.pop_next() {
                return Some(event);
            }
            if self.wake_rx.recv().await.is_none() {
                return self.pop_next();
            }
        }
    }

    /// Receives the next [`CoreEvent`], blocking the current OS thread when the
    /// queue is empty. Intended for synchronous callers outside a Tokio runtime.
    pub fn blocking_recv(&mut self) -> Option<CoreEvent> {
        loop {
            if let Some(event) = self.pop_next() {
                return Some(event);
            }
            if self.wake_rx.blocking_recv().is_none() {
                return self.pop_next();
            }
        }
    }

    /// Attempts to receive the next queued [`CoreEvent`] immediately without blocking.
    pub fn try_recv(&mut self) -> Result<CoreEvent, mpsc::error::TryRecvError> {
        if let Some(event) = self.pop_next() {
            return Ok(event);
        }
        if self.wake_rx.is_closed() {
            // Re-check once after observing close so an event pushed immediately
            // before sender drop is never missed.
            if let Some(event) = self.pop_next() {
                return Ok(event);
            }
            Err(mpsc::error::TryRecvError::Disconnected)
        } else {
            Err(mpsc::error::TryRecvError::Empty)
        }
    }

    /// Returns and resets the count of non-critical or byte-capped delta events
    /// shed under backpressure since the last call.
    ///
    /// When non-zero, the UI consumer can trigger a workspace/conversation resync
    /// from SQLite to reconcile any skipped streaming deltas.
    #[must_use]
    pub fn take_dropped_count(&self) -> u64 {
        let Ok(mut inner) = self.inner.lock() else {
            return 0;
        };
        std::mem::take(&mut inner.dropped_count)
    }

    /// Current number of queued [`CoreEvent`] entries waiting to be consumed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().map_or(0, |inner| inner.queue.len())
    }

    /// Returns `true` if no [`CoreEvent`] entries are currently queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total UTF-8 bytes currently buffered across pending coalesced delta entries.
    #[must_use]
    pub fn pending_delta_bytes(&self) -> usize {
        self.inner.lock().map_or(0, |inner| inner.total_delta_bytes)
    }

    /// Total number of streaming deltas merged in-place since channel creation.
    #[must_use]
    pub fn coalesced_count(&self) -> u64 {
        self.inner.lock().map_or(0, |inner| inner.coalesced_count)
    }
}

impl Drop for CoreEventReceiver {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.receiver_closed = true;
            inner.queue.clear();
            inner.pending_deltas.clear();
            inner.total_delta_bytes = 0;
        }
    }
}

/// Creates a bounded, delta-coalescing [`CoreEvent`] channel pair with default limits.
pub(crate) fn core_event_channel() -> (CoreEventSender, CoreEventReceiver) {
    core_event_channel_with_limits(
        CORE_EVENT_QUEUE_CAPACITY,
        MAX_COALESCED_DELTA_BYTES,
        MAX_TOTAL_COALESCED_DELTA_BYTES,
    )
}

/// Creates a bounded, delta-coalescing [`CoreEvent`] channel pair with custom limits.
pub(crate) fn core_event_channel_with_limits(
    capacity: usize,
    max_coalesced_delta_bytes: usize,
    max_total_delta_bytes: usize,
) -> (CoreEventSender, CoreEventReceiver) {
    let inner = Arc::new(Mutex::new(CoreEventQueueInner::new(
        capacity,
        max_coalesced_delta_bytes,
        max_total_delta_bytes,
    )));
    // Bounded capacity-1 wakeup doorbell (zero unbounded channels).
    let (wake_tx, wake_rx) = mpsc::channel(1);
    (
        CoreEventSender {
            inner: Arc::clone(&inner),
            wake_tx,
        },
        CoreEventReceiver { inner, wake_rx },
    )
}

#[cfg(test)]
mod tests {
    use shale_core::{
        ArenaSessionId, Conversation, ConversationId, ConversationTree, CoreEvent, MessageId,
        MessageStatus, NotificationLevel, ToolCallRecord,
    };

    use super::{CORE_EVENT_QUEUE_CAPACITY, core_event_channel_with_limits};

    #[tokio::test]
    async fn stalled_ui_coalesces_high_rate_deltas_and_delivers_terminal_events_losslessly() {
        let capacity = 16;
        let max_per_stream_bytes = 4 * 1024;
        let max_total_bytes = 8 * 1024;
        let (tx, mut rx) =
            core_event_channel_with_limits(capacity, max_per_stream_bytes, max_total_bytes);

        let conv_id = ConversationId::new();
        let msg_id = MessageId::new();
        let arena_id = ArenaSessionId::new();

        // Simulate a stalled UI consumer while a chat stream + 4 parallel Arena columns
        // emit 20,000 high-rate token deltas (~2 MB raw payload).
        for i in 0..4_000usize {
            assert!(tx.send(CoreEvent::StreamDelta {
                conversation_id: conv_id,
                message_id: msg_id,
                text_delta: format!("tok-{i:04}-"),
                reasoning_delta: Some("r".to_owned()),
            }));
            for col in 0..4usize {
                assert!(tx.send(CoreEvent::ArenaDelta {
                    session_id: arena_id,
                    column_index: col,
                    text_delta: format!("c{col}-{i:04}-"),
                    reasoning_delta: None,
                }));
            }
        }

        // Memory and queue depth must stay strictly bounded even with 20,000 raw deltas
        // emitted and ZERO reads performed by the stalled UI consumer.
        assert!(
            rx.len() <= capacity,
            "queue length {} exceeded capacity {capacity}",
            rx.len()
        );
        assert!(
            rx.pending_delta_bytes() <= max_total_bytes,
            "pending delta bytes {} exceeded cap {max_total_bytes}",
            rx.pending_delta_bytes()
        );
        assert!(rx.coalesced_count() > 0);

        // Emit critical/terminal lifecycle events while the UI is STILL stalled.
        let tool_call = ToolCallRecord::pending(
            "fs",
            "read_file",
            serde_json::json!({ "path": "Cargo.toml" }),
        );
        assert!(tx.send(CoreEvent::ToolApprovalRequested {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call: tool_call.clone(),
        }));
        assert!(tx.send(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: msg_id,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        }));
        for col in 0..4usize {
            assert!(tx.send(CoreEvent::ArenaColumnFinished {
                session_id: arena_id,
                column_index: col,
                usage: None,
                latency: None,
                cost_usd: None,
                status: MessageStatus::Complete,
            }));
        }
        assert!(tx.send(CoreEvent::QuickAskError {
            request_id: 99,
            error: "timeout".to_owned(),
        }));

        // Drop sender and let the UI consumer wake up and drain everything.
        drop(tx);

        let mut saw_tool_approval = false;
        let mut saw_stream_finished = false;
        let mut finished_arena_cols = Vec::new();
        let mut saw_quick_ask_err = false;
        let mut drained_events = 0usize;

        while let Some(ev) = rx.recv().await {
            drained_events += 1;
            match ev {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call: tc,
                } if conversation_id == conv_id && message_id == msg_id && tc == tool_call => {
                    saw_tool_approval = true;
                }
                CoreEvent::StreamFinished {
                    conversation_id,
                    message_id,
                    status: MessageStatus::Complete,
                    ..
                } if conversation_id == conv_id && message_id == msg_id => {
                    saw_stream_finished = true;
                }
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index,
                    status: MessageStatus::Complete,
                    ..
                } if session_id == arena_id => {
                    finished_arena_cols.push(column_index);
                }
                CoreEvent::QuickAskError { request_id: 99, .. } => {
                    saw_quick_ask_err = true;
                }
                _ => {}
            }
        }

        assert!(
            saw_tool_approval,
            "ToolApprovalRequested must not be dropped"
        );
        assert!(saw_stream_finished, "StreamFinished must not be dropped");
        assert_eq!(
            finished_arena_cols,
            vec![0, 1, 2, 3],
            "all ArenaColumnFinished events must be delivered losslessly"
        );
        assert!(saw_quick_ask_err, "QuickAskError must not be dropped");
        assert!(
            drained_events <= capacity * 2,
            "drained event count {drained_events} should remain tightly bounded"
        );
        assert!(
            rx.take_dropped_count() > 0,
            "byte-capped delta shedding should report dropped count for UI resync"
        );
    }

    #[test]
    fn coalescing_preserves_full_text_within_budget_and_respects_conversation_loaded_barrier() {
        let (tx, mut rx) =
            core_event_channel_with_limits(CORE_EVENT_QUEUE_CAPACITY, 64 * 1024, 256 * 1024);

        let conv = Conversation::new("Barrier Test");
        let conv_id = conv.id;
        let msg_id = MessageId::new();

        tx.send(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: msg_id,
            text_delta: "Hello ".to_owned(),
            reasoning_delta: Some("step1 ".to_owned()),
        });
        tx.send(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: msg_id,
            text_delta: "world".to_owned(),
            reasoning_delta: Some("step2".to_owned()),
        });

        // A ConversationLoaded snapshot for the same conversation acts as an ordering barrier.
        tx.send(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(conv)),
        });

        // Deltas emitted after ConversationLoaded must NOT coalesce backward before it.
        tx.send(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: msg_id,
            text_delta: "!".to_owned(),
            reasoning_delta: None,
        });
        tx.send(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: msg_id,
            text_delta: "?".to_owned(),
            reasoning_delta: None,
        });

        assert_eq!(rx.len(), 3);
        assert_eq!(rx.take_dropped_count(), 0);

        match rx.try_recv().expect("first coalesced delta") {
            CoreEvent::StreamDelta {
                text_delta,
                reasoning_delta,
                ..
            } => {
                assert_eq!(text_delta, "Hello world");
                assert_eq!(reasoning_delta.as_deref(), Some("step1 step2"));
            }
            other => panic!("expected first coalesced StreamDelta, got {other:?}"),
        }

        assert!(matches!(
            rx.try_recv().expect("barrier ConversationLoaded"),
            CoreEvent::ConversationLoaded { .. }
        ));

        match rx.try_recv().expect("post-barrier coalesced delta") {
            CoreEvent::StreamDelta {
                text_delta,
                reasoning_delta,
                ..
            } => {
                assert_eq!(text_delta, "!?");
                assert_eq!(reasoning_delta, None);
            }
            other => panic!("expected post-barrier StreamDelta, got {other:?}"),
        }
    }

    #[test]
    fn terminal_events_evict_normal_notifications_when_queue_is_saturated() {
        let capacity = 4;
        let (tx, mut rx) = core_event_channel_with_limits(capacity, 4096, 4096);
        let conv_id = ConversationId::new();
        let msg_id = MessageId::new();

        // Saturate queue with 20 normal notifications.
        for i in 0..20usize {
            tx.send(CoreEvent::Notification {
                level: NotificationLevel::Info,
                title: format!("notice-{i}"),
                message: "burst".to_owned(),
            });
        }
        assert_eq!(rx.len(), capacity);

        // Emit terminal StreamError and StreamFinished; both must survive.
        tx.send(CoreEvent::StreamError {
            conversation_id: conv_id,
            message_id: msg_id,
            error: "rate limited".to_owned(),
        });
        tx.send(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: msg_id,
            usage: None,
            latency: None,
            status: MessageStatus::Error("rate limited".to_owned()),
        });
        assert_eq!(rx.len(), capacity);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CoreEvent::StreamError { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CoreEvent::StreamFinished { .. }))
        );
    }

    #[test]
    fn dropping_receiver_immediately_closes_sender_and_releases_buffered_events() {
        let (tx, rx) = core_event_channel_with_limits(16, 4096, 4096);
        assert!(!tx.is_closed());
        assert!(tx.send(CoreEvent::QuickAskTriggered));
        assert_eq!(rx.len(), 1);

        drop(rx);
        assert!(tx.is_closed());
        assert!(!tx.send(CoreEvent::QuickAskTriggered));
    }
}
