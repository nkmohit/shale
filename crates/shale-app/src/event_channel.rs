//! Bounded queue that carries [`CoreEvent`]s from the engine to one window.
//!
//! The engine never waits for a window, so a window that stops reading (a long
//! layout, a suspended process) must not make the queue grow with every token.
//! What happens to an event that has to wait depends on what it carries:
//!
//! - **Text** of a growing reply is appended to the text of the same reply that is
//!   already waiting, in order. Text is never dropped, so the queue holds at most one
//!   copy of what the running replies produced.
//! - **Snapshots** carry a complete state. Once the window is behind, a newer one
//!   takes the place of the older one.
//! - **Refreshable** events only repeat what a window can load again. They are the
//!   only ones dropped when the queue is full, oldest first, and
//!   [`CoreEventReceiver::take_missed`] then tells the window to load its state again.
//! - **Everything else** (approvals, errors, ends of replies, results the user asked
//!   for) is always delivered, even if the queue exceeds its capacity.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use shale_core::{
    ArenaSessionId, ConversationId, CoreEvent, CostPeriod, MessageId, NotificationLevel,
    ProviderId, ProviderKind, WindowId,
};
use tokio::sync::mpsc;

/// Number of waiting events from which [refreshable](self) events are dropped.
pub const CORE_EVENT_QUEUE_CAPACITY: usize = 2048;

/// Number of waiting events from which a new snapshot replaces the one that waits.
///
/// A window takes this many per wakeup, so a window that keeps up sees every snapshot.
const BEHIND_THRESHOLD: usize = 64;

/// Identifies the queued event that a later one can be merged into or replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EventKey {
    ChatText(ConversationId, MessageId),
    ArenaText(ArenaSessionId, usize),
    QuickAskText(WindowId, u64),
    Conversations,
    ConversationTree(ConversationId),
    Providers,
    Models(Option<ProviderId>, ProviderKind),
    Presets,
    SyncStatus,
    PromptTemplates,
    Preferences,
    WebSearchKeys,
    McpServers,
    McpCatalog,
    ModelVisionSupport,
    KnowledgeFolders,
    IndexedFiles,
    SearchResults(WindowId),
    /// The flag tells whether the event also carries the monthly summary, which a
    /// later event without one must not discard.
    CostSummary(CostPeriod, bool),
    RatingSummary(CostPeriod),
    ArenaLeaderboard,
    LocalRuntimes,
    HotkeyStatus,
    SecretStoreStatus,
    ToolRound(ConversationId, MessageId),
}

/// How an event may be treated while it waits. See the [module documentation](self).
enum Delivery {
    Text(EventKey),
    Snapshot(EventKey),
    Refreshable,
    Always,
}

/// Decides how `event` may be treated while it waits.
///
/// There is no wildcard arm on purpose. A new event is `Refreshable` only if
/// `AppCommand::SyncWindowState` or reloading the open conversation brings its content
/// back. If in doubt, use `Always`.
fn delivery(event: &CoreEvent) -> Delivery {
    match event {
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            ..
        } => Delivery::Text(EventKey::ChatText(*conversation_id, *message_id)),
        CoreEvent::ToolRoundProgress {
            conversation_id,
            message_id,
            ..
        } => Delivery::Snapshot(EventKey::ToolRound(*conversation_id, *message_id)),
        CoreEvent::ArenaDelta {
            session_id,
            column_index,
            ..
        } => Delivery::Text(EventKey::ArenaText(*session_id, *column_index)),
        CoreEvent::QuickAskDelta {
            window_id,
            request_id,
            ..
        } => Delivery::Text(EventKey::QuickAskText(*window_id, *request_id)),

        CoreEvent::ConversationsLoaded { .. } => Delivery::Snapshot(EventKey::Conversations),
        CoreEvent::ConversationLoaded { tree } => {
            Delivery::Snapshot(EventKey::ConversationTree(tree.conversation().id))
        }
        CoreEvent::ProvidersUpdated { .. } => Delivery::Snapshot(EventKey::Providers),
        CoreEvent::ModelsUpdated {
            provider_id,
            provider,
            ..
        } => Delivery::Snapshot(EventKey::Models(*provider_id, *provider)),
        CoreEvent::PresetsUpdated { .. } => Delivery::Snapshot(EventKey::Presets),
        CoreEvent::SyncStatusChanged { .. } => Delivery::Snapshot(EventKey::SyncStatus),
        CoreEvent::PromptTemplatesUpdated { .. } => Delivery::Snapshot(EventKey::PromptTemplates),
        CoreEvent::PreferencesLoaded { .. } => Delivery::Snapshot(EventKey::Preferences),
        CoreEvent::WebSearchKeysUpdated { .. } => Delivery::Snapshot(EventKey::WebSearchKeys),
        CoreEvent::McpCatalogUpdated { .. } => Delivery::Snapshot(EventKey::McpCatalog),
        CoreEvent::ModelVisionSupportLoaded { .. } => {
            Delivery::Snapshot(EventKey::ModelVisionSupport)
        }
        CoreEvent::McpServersUpdated { .. } => Delivery::Snapshot(EventKey::McpServers),
        CoreEvent::KnowledgeFoldersUpdated { .. } => Delivery::Snapshot(EventKey::KnowledgeFolders),
        CoreEvent::IndexedFilesLoaded { .. } => Delivery::Snapshot(EventKey::IndexedFiles),
        CoreEvent::SearchResults { window_id, .. } => {
            Delivery::Snapshot(EventKey::SearchResults(*window_id))
        }
        CoreEvent::CostSummaryUpdated {
            period,
            monthly_summary,
            ..
        } => Delivery::Snapshot(EventKey::CostSummary(*period, monthly_summary.is_some())),
        CoreEvent::RatingSummaryUpdated { period, .. } => {
            Delivery::Snapshot(EventKey::RatingSummary(*period))
        }
        CoreEvent::ArenaLeaderboard { .. } => Delivery::Snapshot(EventKey::ArenaLeaderboard),
        CoreEvent::LocalRuntimesDiscovered { .. } => Delivery::Snapshot(EventKey::LocalRuntimes),
        CoreEvent::GlobalHotkeyStatusUpdated { .. } => Delivery::Snapshot(EventKey::HotkeyStatus),
        CoreEvent::SecretStoreStatusChanged { .. } => {
            Delivery::Snapshot(EventKey::SecretStoreStatus)
        }

        CoreEvent::ConversationUpdated { .. }
        | CoreEvent::ConversationSummaryUpdated { .. }
        | CoreEvent::MessageAdded { .. }
        | CoreEvent::InactiveMessageAdded { .. }
        // `SyncWindowState` reports every run with its latest progress.
        | CoreEvent::KnowledgeIndexProgress { .. }
        // The next progress of the download, or its end, takes the place of this one.
        | CoreEvent::LocalModelPullProgressed { .. } => Delivery::Refreshable,
        // Progress and success messages cannot be loaded again, but a window shows only
        // the newest few of them anyway. Warnings also report failures, so they stay.
        CoreEvent::Notification { level, .. }
        | CoreEvent::WindowNotification { level, .. } => match level {
            NotificationLevel::Info | NotificationLevel::Success => Delivery::Refreshable,
            NotificationLevel::Warning | NotificationLevel::Error => Delivery::Always,
        },

        CoreEvent::ConversationLoadFailed { .. }
        | CoreEvent::ConversationCreated { .. }
        | CoreEvent::ConversationCreateFailed { .. }
        | CoreEvent::ComposerDraftLoaded { .. }
        | CoreEvent::SendRejected { .. }
        | CoreEvent::EditRejected { .. }
        | CoreEvent::ConversationSelectionNotSaved { .. }
        | CoreEvent::FolderSaveFinished { .. }
        | CoreEvent::LibraryTransferUpdated { .. }
        | CoreEvent::ConversationsSynced { .. }
        | CoreEvent::MessageAttachmentAdded { .. }
        | CoreEvent::ArenaPromptReturned { .. }
        | CoreEvent::ArenaLeavesDevice { .. }
        | CoreEvent::ArenaAttachmentAdded { .. }
        | CoreEvent::McpPausedServersUpdated { .. }
        | CoreEvent::LocalModelsListed { .. }
        | CoreEvent::LocalModelsListFailed { .. }
        | CoreEvent::LocalModelPullEnded { .. }
        | CoreEvent::ProviderKeysUnreadable { .. }
        | CoreEvent::PresetNotSaved { .. }
        | CoreEvent::StoredDataUnreadable { .. }
        | CoreEvent::HtmlExportReported { .. }
        | CoreEvent::ConversationBranchesCounted { .. }
        | CoreEvent::MessageDeletePending { .. }
        | CoreEvent::MessageDeleted { .. }
        | CoreEvent::MessageDeleteFailed { .. }
        | CoreEvent::StreamTextWasReasoning { .. }
        | CoreEvent::StreamFallback { .. }
        | CoreEvent::TokensMeasured(_)
        | CoreEvent::ReplySaveStateChanged { .. }
        | CoreEvent::ArenaTextWasReasoning { .. }
        | CoreEvent::ArenaColumnRestarted { .. }
        | CoreEvent::BranchesAdded { .. }
        | CoreEvent::ArenaRunEnded { .. }
        | CoreEvent::ArenaSessionsListed { .. }
        | CoreEvent::ArenaSessionsListFailed { .. }
        | CoreEvent::ArenaSessionLoaded { .. }
        | CoreEvent::ArenaSessionDeleted { .. }
        | CoreEvent::ArenaLeaderboardFailed
        | CoreEvent::QuickAskTextWasReasoning { .. }
        | CoreEvent::QuickAskPromotionFailed { .. }
        | CoreEvent::McpContextReady { .. }
        | CoreEvent::McpContextFailed { .. }
        | CoreEvent::McpCompletionsReady { .. }
        | CoreEvent::McpAuthUpdated { .. }
        | CoreEvent::McpElicitationsUpdated { .. }
        | CoreEvent::SearchConversationHits { .. }
        | CoreEvent::SearchFailed { .. }
        | CoreEvent::ToolRefusalsUpdated { .. }
        | CoreEvent::PreferencesNotSaved
        | CoreEvent::PreferenceChangeFailed { .. }
        | CoreEvent::AlwaysAllowChanged { .. }
        | CoreEvent::KnowledgeFolderProposed { .. }
        | CoreEvent::KnowledgeIndexEnded { .. }
        | CoreEvent::KnowledgeIndexesRunning { .. }
        | CoreEvent::ConversationKnowledgeOverridesUpdated { .. }
        | CoreEvent::KnowledgeDisclosureRequired { .. }
        | CoreEvent::SchemaChangedUnderneath { .. }
        | CoreEvent::DatabaseRestoreChanged { .. }
        | CoreEvent::DatabaseMaintenanceStatusUpdated { .. }
        | CoreEvent::DatabaseCompactionFinished { .. }
        | CoreEvent::AttachmentBlobGcFinished { .. }
        | CoreEvent::AttachmentBlobGcFailed { .. }
        | CoreEvent::UsageByDayUpdated { .. }
        | CoreEvent::UsageByDayFailed { .. }
        | CoreEvent::DictationUpdated { .. }
        | CoreEvent::ReadAloudUpdated { .. }
        | CoreEvent::AudioModelsListed { .. }
        | CoreEvent::SaveDestinationChecked { .. }
        | CoreEvent::ExportNeedsReplaceConfirmation { .. }
        | CoreEvent::ReplyRated { .. }
        | CoreEvent::ConversationDeleted { .. }
        | CoreEvent::StreamFinished { .. }
        | CoreEvent::StreamError { .. }
        | CoreEvent::ArenaStarted { .. }
        | CoreEvent::ArenaColumnFinished { .. }
        | CoreEvent::ArenaWinnerPicked { .. }
        | CoreEvent::QuickAskCompleted { .. }
        | CoreEvent::QuickAskError { .. }
        | CoreEvent::QuickAskTriggered
        | CoreEvent::ToolApprovalRequested { .. }
        | CoreEvent::ToolCallUpdated { .. }
        // Results are read against the last status, so the two must keep their order.
        | CoreEvent::SearchIndexStatusChanged { .. }
        | CoreEvent::KnowledgeFolderIndexed { .. }
        | CoreEvent::KnowledgeCitationsLoaded { .. }
        | CoreEvent::KnowledgePreviewResults { .. }
        | CoreEvent::ContextAttachmentReady { .. }
        | CoreEvent::ContextAttachmentFailed { .. }
        | CoreEvent::UpdateCheckCompleted { .. }
        | CoreEvent::UpdateDownloadUpdated { .. }
        | CoreEvent::ExternalConfigImported { .. }
        | CoreEvent::ImportCompleted { .. }
        | CoreEvent::ThemesImported { .. }
        | CoreEvent::BudgetThresholdCrossed { .. }
        | CoreEvent::BranchCompacted { .. }
        | CoreEvent::BranchCompactionFailed { .. }
        | CoreEvent::OpenUrlActionRequested { .. }
        | CoreEvent::ImportFileProposed { .. }
        | CoreEvent::McpInstallProposed { .. }
        | CoreEvent::StreamContextTrimmed { .. }
        | CoreEvent::AttachmentBlobLoaded { .. }
        | CoreEvent::MessageRequestLoaded { .. } => Delivery::Always,
    }
}

/// Appends the text of `newer` to `waiting`. Both belong to the same reply.
fn append_text(waiting: &mut CoreEvent, newer: CoreEvent) {
    if let (
        CoreEvent::StreamDelta {
            text_delta: text,
            reasoning_delta: reasoning,
            ..
        }
        | CoreEvent::ArenaDelta {
            text_delta: text,
            reasoning_delta: reasoning,
            ..
        }
        | CoreEvent::QuickAskDelta {
            text_delta: text,
            reasoning_delta: reasoning,
            ..
        },
        CoreEvent::StreamDelta {
            text_delta: newer_text,
            reasoning_delta: newer_reasoning,
            ..
        }
        | CoreEvent::ArenaDelta {
            text_delta: newer_text,
            reasoning_delta: newer_reasoning,
            ..
        }
        | CoreEvent::QuickAskDelta {
            text_delta: newer_text,
            reasoning_delta: newer_reasoning,
            ..
        },
    ) = (waiting, newer)
    {
        text.push_str(&newer_text);
        if let Some(newer_reasoning) = newer_reasoning {
            reasoning
                .get_or_insert_with(String::new)
                .push_str(&newer_reasoning);
        }
    }
}

struct QueuedEvent {
    /// Position in the order of arrival. The queue is always sorted by it.
    seq: u64,
    key: Option<EventKey>,
    refreshable: bool,
    event: CoreEvent,
}

#[derive(Default)]
struct EventQueue {
    capacity: usize,
    next_seq: u64,
    events: VecDeque<QueuedEvent>,
    /// `seq` of the waiting event that the next one with the same key merges into or
    /// replaces.
    latest: HashMap<EventKey, u64>,
    missed: u64,
    closed: bool,
}

impl EventQueue {
    fn push(&mut self, event: CoreEvent) {
        self.end_merging_before(&event);
        let delivery = delivery(&event);
        let key = match delivery {
            Delivery::Text(key) => {
                if let Some(index) = self.index_of(key) {
                    append_text(&mut self.events[index].event, event);
                    return;
                }
                Some(key)
            }
            Delivery::Snapshot(key) => {
                if self.events.len() >= BEHIND_THRESHOLD
                    && let Some(index) = self.index_of(key)
                {
                    self.events.remove(index);
                }
                Some(key)
            }
            Delivery::Refreshable | Delivery::Always => None,
        };
        let refreshable = matches!(delivery, Delivery::Refreshable);

        if self.events.len() >= self.capacity {
            // A failure that repeats, such as a full disk, needs only one message.
            if matches!(
                event,
                CoreEvent::Notification { .. } | CoreEvent::WindowNotification { .. }
            ) && !refreshable
                && self.events.iter().any(|queued| queued.event == event)
            {
                return;
            }
            if let Some(oldest) = self.events.iter().position(|queued| queued.refreshable) {
                self.events.remove(oldest);
                self.missed += 1;
            } else if refreshable {
                self.missed += 1;
                return;
            }
        }

        let seq = self.next_seq;
        self.next_seq += 1;
        if let Some(key) = key {
            self.latest.insert(key, seq);
        }
        self.events.push_back(QueuedEvent {
            seq,
            key,
            refreshable,
            event,
        });
    }

    fn index_of(&self, key: EventKey) -> Option<usize> {
        let seq = self.latest.get(&key)?;
        self.events
            .binary_search_by_key(seq, |queued| queued.seq)
            .ok()
    }

    /// Stops merging into waiting events that `event` must not be overtaken by.
    ///
    /// Text that arrives after a snapshot of its conversation is not part of that
    /// snapshot. Joined to text from before it, the snapshot would erase it.
    fn end_merging_before(&mut self, event: &CoreEvent) {
        match event {
            CoreEvent::ConversationLoaded { tree } => {
                let loaded_id = tree.conversation().id;
                self.latest.retain(|key, _| match key {
                    EventKey::ChatText(conversation_id, _) => *conversation_id != loaded_id,
                    // A window that waits for a new conversation opens the first one that
                    // is loaded, so two different ones must keep their order.
                    EventKey::ConversationTree(conversation_id) => *conversation_id == loaded_id,
                    _ => true,
                });
            }
            CoreEvent::ConversationDeleted { conversation_id } => {
                self.latest.retain(|key, _| {
                    !matches!(
                        key,
                        EventKey::ChatText(id, _) | EventKey::ConversationTree(id)
                            if id == conversation_id
                    )
                });
            }
            CoreEvent::MessageAdded {
                conversation_id,
                message,
            }
            | CoreEvent::InactiveMessageAdded {
                conversation_id,
                message,
                ..
            } => {
                self.latest
                    .remove(&EventKey::ChatText(*conversation_id, message.id));
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                ..
            }
            | CoreEvent::StreamTextWasReasoning {
                conversation_id,
                message_id,
                ..
            }
            | CoreEvent::StreamFallback {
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
                self.latest
                    .remove(&EventKey::ChatText(*conversation_id, *message_id));
            }
            CoreEvent::ArenaStarted { session, .. } => {
                self.latest.retain(
                    |key, _| !matches!(key, EventKey::ArenaText(id, _) if *id == session.id),
                );
            }
            CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                ..
            }
            | CoreEvent::ArenaTextWasReasoning {
                session_id,
                column_index,
                ..
            }
            | CoreEvent::ArenaColumnRestarted {
                session_id,
                column_index,
                ..
            } => {
                self.latest
                    .remove(&EventKey::ArenaText(*session_id, *column_index));
            }
            CoreEvent::QuickAskCompleted {
                window_id,
                request_id,
                ..
            }
            | CoreEvent::QuickAskTextWasReasoning {
                window_id,
                request_id,
                ..
            }
            | CoreEvent::QuickAskError {
                window_id,
                request_id,
                ..
            } => {
                self.latest
                    .remove(&EventKey::QuickAskText(*window_id, *request_id));
            }
            _ => {}
        }
    }

    fn pop(&mut self) -> Option<CoreEvent> {
        let queued = self.events.pop_front()?;
        if let Some(key) = queued.key
            && self.latest.get(&key) == Some(&queued.seq)
        {
            self.latest.remove(&key);
        }
        Some(queued.event)
    }
}

/// The queue keeps its invariants between calls, so a panic elsewhere while the lock
/// was held is no reason to lose events.
fn lock(queue: &Mutex<EventQueue>) -> MutexGuard<'_, EventQueue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sending half of the queue, held by the engine.
#[derive(Clone)]
pub struct CoreEventSender {
    queue: Arc<Mutex<EventQueue>>,
    /// Holds at most one wakeup. If one is already waiting, the receiver has yet to
    /// look at the queue and will find the new event too.
    wake_tx: mpsc::Sender<()>,
}

impl CoreEventSender {
    /// Queues `event` without waiting. Returns `false` if the window is gone.
    pub fn send(&self, event: CoreEvent) -> bool {
        {
            let mut queue = lock(&self.queue);
            if queue.closed {
                return false;
            }
            queue.push(event);
        }
        let _ = self.wake_tx.try_send(());
        true
    }
}

/// Receiving half of the queue, held by the primary window (or a test).
pub struct CoreEventReceiver {
    queue: Arc<Mutex<EventQueue>>,
    wake_rx: mpsc::Receiver<()>,
}

impl CoreEventReceiver {
    /// Waits for the next event. Returns `None` once the engine is gone and nothing waits.
    ///
    /// Cancel safe: an event is taken only in the poll that returns it.
    pub async fn recv(&mut self) -> Option<CoreEvent> {
        loop {
            let event = lock(&self.queue).pop();
            if event.is_some() {
                return event;
            }
            if self.wake_rx.recv().await.is_none() {
                return lock(&self.queue).pop();
            }
        }
    }

    /// Like [`Self::recv`], for threads outside a Tokio runtime.
    pub fn blocking_recv(&mut self) -> Option<CoreEvent> {
        loop {
            let event = lock(&self.queue).pop();
            if event.is_some() {
                return event;
            }
            if self.wake_rx.blocking_recv().is_none() {
                return lock(&self.queue).pop();
            }
        }
    }

    /// Takes the next event if one is waiting.
    pub fn try_recv(&mut self) -> Result<CoreEvent, mpsc::error::TryRecvError> {
        // Read before the queue: the last event may arrive just before the engine goes.
        let engine_gone = self.wake_rx.is_closed();
        lock(&self.queue).pop().ok_or(if engine_gone {
            mpsc::error::TryRecvError::Disconnected
        } else {
            mpsc::error::TryRecvError::Empty
        })
    }

    /// Returns how many events were dropped since the last call.
    ///
    /// If this is not zero, the window must load its state again. The answer is queued
    /// behind everything that still waits, so it is safe to ask for it at once.
    #[must_use]
    pub fn take_missed(&self) -> u64 {
        std::mem::take(&mut lock(&self.queue).missed)
    }

    /// Number of events that are waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.queue).events.len()
    }

    /// Whether no event is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for CoreEventReceiver {
    fn drop(&mut self) {
        let mut queue = lock(&self.queue);
        queue.closed = true;
        queue.events = VecDeque::new();
        queue.latest = HashMap::new();
    }
}

/// Creates a connected sender and receiver.
#[must_use]
pub fn core_event_channel() -> (CoreEventSender, CoreEventReceiver) {
    with_capacity(CORE_EVENT_QUEUE_CAPACITY)
}

fn with_capacity(capacity: usize) -> (CoreEventSender, CoreEventReceiver) {
    let queue = Arc::new(Mutex::new(EventQueue {
        capacity,
        ..EventQueue::default()
    }));
    let (wake_tx, wake_rx) = mpsc::channel(1);
    (
        CoreEventSender {
            queue: Arc::clone(&queue),
            wake_tx,
        },
        CoreEventReceiver { queue, wake_rx },
    )
}

#[cfg(test)]
mod tests {
    use shale_core::{
        ArenaColumn, ArenaSession, Conversation, ConversationTree, Message, MessageStatus,
        ModelParams, ToolCallRecord,
    };
    use shale_ui::ShaleUiState;

    use super::*;

    fn notice(level: NotificationLevel, message: impl Into<String>) -> CoreEvent {
        CoreEvent::Notification {
            level,
            title: "Notice".into(),
            message: message.into(),
        }
    }

    fn info(message: impl Into<String>) -> CoreEvent {
        notice(NotificationLevel::Info, message)
    }

    fn chat_text(tree: &ConversationTree, message_id: MessageId, text: &str) -> CoreEvent {
        CoreEvent::StreamDelta {
            conversation_id: tree.conversation().id,
            message_id,
            text_delta: text.into(),
            reasoning_delta: None,
        }
    }

    fn drain(events: &mut CoreEventReceiver) -> Vec<CoreEvent> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    /// A conversation with one reply that is being generated.
    fn streaming_chat() -> (ConversationTree, MessageId) {
        let conversation = Conversation::new("Chat");
        let conversation_id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let user_id = tree
            .insert_message(Message::user(conversation_id, None, "Hello"))
            .expect("insert user message");
        let reply = Message::assistant(
            conversation_id,
            Some(user_id),
            ProviderKind::OpenAiCompatible,
            "model",
            "",
            MessageStatus::Streaming,
        );
        let reply_id = tree.insert_message(reply).expect("insert reply");
        (tree, reply_id)
    }

    /// Issue #292: a window that reads nothing while a chat, four Arena columns and a
    /// Quick Ask stream must still show every character, every approval and every end.
    #[test]
    fn stalled_window_gets_all_text_in_order_from_a_short_queue() {
        const DELTAS: usize = 4_000;
        let (tx, mut rx) = with_capacity(16);
        let (tree, reply_id) = streaming_chat();
        let conversation_id = tree.conversation().id;
        let column =
            || ArenaColumn::new(ProviderKind::OpenAiCompatible, "m", ModelParams::default());
        let session =
            ArenaSession::new("Compare", (0..4).map(|_| column()).collect()).expect("session");
        let session_id = session.id;

        let mut window = ShaleUiState::default();
        window.quick_ask.active_request_id = Some(7);
        let other_window = WindowId::new();
        tx.send(CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        });
        tx.send(CoreEvent::ArenaStarted {
            window_id: window.window_id,
            session: Box::new(session),
        });
        let mut expected = String::new();
        for i in 0..DELTAS {
            let text = format!("{i} ");
            expected.push_str(&text);
            tx.send(chat_text(&tree, reply_id, &text));
            for column_index in 0..4 {
                tx.send(CoreEvent::ArenaDelta {
                    session_id,
                    column_index,
                    text_delta: text.clone(),
                    reasoning_delta: Some(text.clone()),
                });
            }
            // Requests are numbered per window, so another window can use the same number.
            tx.send(CoreEvent::QuickAskDelta {
                window_id: other_window,
                request_id: 7,
                text_delta: "not for this window".into(),
                reasoning_delta: None,
            });
            tx.send(CoreEvent::QuickAskDelta {
                window_id: window.window_id,
                request_id: 7,
                text_delta: text,
                reasoning_delta: None,
            });
            tx.send(info(format!("progress {i}")));
        }
        assert_eq!(rx.len(), 16);

        let tool_call = ToolCallRecord::pending("fs", "read_file", serde_json::json!({}));
        tx.send(CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id: reply_id,
            tool_call: tool_call.clone(),
        });
        tx.send(chat_text(&tree, reply_id, "after the tool"));
        tx.send(CoreEvent::StreamFinished {
            pricing: None,
            conversation_id,
            message_id: reply_id,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        });
        for column_index in 0..4 {
            tx.send(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                pricing: None,
                status: MessageStatus::Complete,
                error_kind: None,
            });
        }
        tx.send(CoreEvent::QuickAskCompleted {
            pricing: None,
            window_id: window.window_id,
            request_id: 7,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        });
        assert!(rx.len() <= 24, "only ends may exceed the capacity");
        assert!(rx.take_missed() > 0, "progress messages were dropped");

        for event in drain(&mut rx) {
            let _ = window.apply_core_event(event);
        }
        let reply = window
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(reply_id))
            .expect("reply is shown");
        assert_eq!(reply.content, format!("{expected}after the tool"));
        assert_eq!(reply.tool_calls, [tool_call]);
        assert_eq!(reply.status, MessageStatus::Complete);
        for column in &window
            .arena_session
            .as_ref()
            .expect("Arena is shown")
            .columns
        {
            assert_eq!(column.content, expected);
            assert_eq!(column.reasoning.as_deref(), Some(expected.as_str()));
            assert_eq!(column.status, MessageStatus::Complete);
        }
        assert_eq!(window.quick_ask.response, expected);
        assert_eq!(
            window.quick_ask.response_status,
            Some(MessageStatus::Complete)
        );
    }

    #[test]
    fn overflow_drops_only_what_can_be_loaded_again_and_reports_it() {
        let (tx, mut rx) = with_capacity(4);
        for i in 0..4 {
            tx.send(info(i.to_string()));
        }
        assert_eq!(rx.take_missed(), 0, "a full queue has lost nothing yet");

        let failures: Vec<_> = (0..10)
            .map(|i| notice(NotificationLevel::Error, format!("failure {i}")))
            .collect();
        for failure in &failures {
            tx.send(failure.clone());
        }
        assert_eq!(rx.take_missed(), 4, "the failures displaced every message");
        tx.send(info("no room"));
        assert_eq!(rx.take_missed(), 1);
        assert_eq!(rx.take_missed(), 0, "reported only once");

        tx.send(failures[0].clone());
        assert_eq!(drain(&mut rx), failures, "a repeated failure is shown once");
    }

    /// A snapshot replaces the text on screen, so text sent after it must arrive after it.
    #[test]
    fn text_is_not_moved_across_a_snapshot_of_its_conversation() {
        let (tx, mut rx) = core_event_channel();
        let (tree, reply_id) = streaming_chat();
        let loaded = CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        };
        for text in ["a", "b"] {
            tx.send(chat_text(&tree, reply_id, text));
        }
        tx.send(loaded.clone());
        for text in ["c", "d"] {
            tx.send(chat_text(&tree, reply_id, text));
        }
        assert_eq!(
            drain(&mut rx),
            [
                chat_text(&tree, reply_id, "ab"),
                loaded,
                chat_text(&tree, reply_id, "cd"),
            ]
        );
    }

    #[test]
    fn newer_snapshot_replaces_the_older_one_once_the_window_is_behind() {
        let status = |volatile| CoreEvent::SecretStoreStatusChanged {
            volatile,
            reason: None,
        };
        let (tx, mut rx) = core_event_channel();
        tx.send(status(true));
        tx.send(status(false));
        assert_eq!(rx.len(), 2, "a window that keeps up sees both");
        for i in 0..BEHIND_THRESHOLD {
            tx.send(info(i.to_string()));
        }
        for i in 0..100 {
            tx.send(status(i % 2 == 0));
        }
        assert_eq!(rx.len(), BEHIND_THRESHOLD + 2);
        assert_eq!(rx.take_missed(), 0, "nothing was lost");
        assert_eq!(drain(&mut rx).last(), Some(&status(false)));
    }

    /// A window that waits for its new chat opens the first chat that is loaded, and
    /// sends the queued first message there.
    #[test]
    fn loaded_conversations_keep_their_order() {
        let (tx, mut rx) = core_event_channel();
        for i in 0..BEHIND_THRESHOLD {
            tx.send(info(i.to_string()));
        }
        let (new_chat, _) = streaming_chat();
        let (other, _) = streaming_chat();
        for tree in [&new_chat, &other, &new_chat, &new_chat] {
            tx.send(CoreEvent::ConversationLoaded {
                tree: Box::new(tree.clone()),
            });
        }
        let loaded: Vec<_> = drain(&mut rx)
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
                _ => None,
            })
            .collect();
        let (new_id, other_id) = (new_chat.conversation().id, other.conversation().id);
        assert_eq!(loaded, [new_id, other_id, new_id]);
    }

    #[tokio::test]
    async fn closing_either_side_ends_the_other() {
        let (tx, mut rx) = core_event_channel();
        let waiting = tokio::spawn(async move { (rx.recv().await, rx.recv().await) });
        tokio::task::yield_now().await;
        tx.send(info("last"));
        drop(tx);
        assert_eq!(waiting.await.expect("reader"), (Some(info("last")), None));

        let (tx, rx) = core_event_channel();
        assert!(tx.send(info("unread")));
        drop(rx);
        assert!(!tx.send(info("nobody reads this")));
        assert!(lock(&tx.queue).events.is_empty(), "memory is released");
    }
}
