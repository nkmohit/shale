//! What happens in conversations and Arena runs that the user is not looking at: which replies
//! are running, which ended unseen, and which tools wait for an approval.
//!
//! Everything here follows from [`shale_core::CoreEvent`]s and lives in memory only. After a
//! restart no reply is running and no tool waits, because the engine stops both, so there is
//! nothing to restore. Marks for unseen replies are not restored either.

use std::collections::HashMap;

use shale_core::{
    ArenaSession, ConversationId, ConversationTree, FolderId, MessageId, MessageStatus,
    NotificationLevel, ToolApprovalState, ToolCallId,
};

use crate::state::{AppMode, ShaleUiState, ToastMessage};

/// Longest error text, in characters, quoted for a failed Arena model.
const MAX_ARENA_ERROR_CHARS: usize = 100;

/// A place where work runs that the user may not be looking at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivitySource {
    Conversation(ConversationId),
    Arena,
}

impl ActivitySource {
    /// Identifies this source in a system notification.
    pub(crate) fn notification_tag(self) -> String {
        match self {
            Self::Conversation(id) => format!("shale/conversation/{id}"),
            Self::Arena => "shale/arena".to_owned(),
        }
    }

    pub(crate) fn from_notification_tag(tag: &str) -> Option<Self> {
        match tag.strip_prefix("shale/")? {
            "arena" => Some(Self::Arena),
            other => ConversationId::parse_str(other.strip_prefix("conversation/")?)
                .ok()
                .map(Self::Conversation),
        }
    }
}

/// The state shown beside a conversation or the Arena, from least to most urgent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActivityMark {
    /// Ended normally and not looked at yet.
    New,
    /// Ended with an error and not looked at yet.
    Failed,
    Running,
    /// A tool does not start until the user allows or denies it.
    NeedsApproval,
}

impl ActivityMark {
    pub(crate) const ALL_BY_URGENCY: [Self; 4] =
        [Self::NeedsApproval, Self::Running, Self::Failed, Self::New];

    /// Text for tooltips and screen readers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::New => "New reply",
            Self::Failed => "Reply failed",
            Self::Running => "Reply running",
            Self::NeedsApproval => "Needs approval",
        }
    }

    /// Like [`Self::label`], for an Arena run.
    #[must_use]
    pub const fn arena_label(self) -> &'static str {
        match self {
            Self::New => "Run finished",
            Self::Failed => "Run finished with errors",
            Self::Running => "Run in progress",
            Self::NeedsApproval => "Needs approval",
        }
    }
}

/// How work ended that the user has not looked at since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Finished,
    Failed,
}

impl Outcome {
    /// `None` if there is nothing to report: the work still runs, or the user stopped it.
    fn of(status: &MessageStatus) -> Option<Self> {
        match status {
            MessageStatus::Error(_) => Some(Self::Failed),
            MessageStatus::Pending | MessageStatus::Streaming | MessageStatus::Cancelled => None,
            // Any other way to end leaves an answer to read.
            _ => Some(Self::Finished),
        }
    }

    const fn mark(self) -> ActivityMark {
        match self {
            Self::Finished => ActivityMark::New,
            Self::Failed => ActivityMark::Failed,
        }
    }
}

/// Something the user may want to be told about if they are looking elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityEvent {
    ApprovalRequested(ConversationId),
    ReplyEnded {
        conversation_id: ConversationId,
        failed: bool,
    },
    ArenaEnded {
        failed: bool,
    },
}

impl ActivityEvent {
    pub(crate) const fn source(self) -> ActivitySource {
        match self {
            Self::ApprovalRequested(id)
            | Self::ReplyEnded {
                conversation_id: id,
                ..
            } => ActivitySource::Conversation(id),
            Self::ArenaEnded { .. } => ActivitySource::Arena,
        }
    }

    /// Text for a system notification. Others may see the screen, so it holds no message text,
    /// no tool name or arguments, and no conversation title, which is made from a message.
    pub(crate) const fn system_text(self) -> (&'static str, &'static str) {
        match self {
            Self::ApprovalRequested(_) => (
                "A tool needs your approval",
                "Open Shale to review it. It does not run until you allow it.",
            ),
            Self::ReplyEnded { failed: false, .. } => {
                ("Reply finished", "A new reply is ready in Shale.")
            }
            Self::ReplyEnded { failed: true, .. } => {
                ("Reply failed", "Open Shale to see what went wrong.")
            }
            Self::ArenaEnded { failed: false } => {
                ("Arena run finished", "The responses are ready in Shale.")
            }
            Self::ArenaEnded { failed: true } => (
                "Arena run finished with errors",
                "Open Shale to see which models failed.",
            ),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ConversationActivity {
    running: Vec<MessageId>,
    /// Tool calls waiting for a decision, oldest first.
    waiting: Vec<(MessageId, ToolCallId)>,
    unseen: Option<Outcome>,
}

impl ConversationActivity {
    fn mark(&self) -> Option<ActivityMark> {
        if !self.waiting.is_empty() {
            Some(ActivityMark::NeedsApproval)
        } else if !self.running.is_empty() {
            Some(ActivityMark::Running)
        } else {
            self.unseen.map(Outcome::mark)
        }
    }

    fn start(&mut self, message_id: MessageId) {
        if !self.running.contains(&message_id) {
            self.running.push(message_id);
            self.unseen = None;
        }
    }
}

/// Activity in all conversations, and the unseen result of the last Arena run. Holds an entry only
/// for conversations that have a mark.
#[derive(Debug, Clone, Default)]
pub struct ActivityTracker {
    conversations: HashMap<ConversationId, ConversationActivity>,
    arena: Option<Outcome>,
}

impl ActivityTracker {
    pub(crate) fn reply_running(&mut self, id: ConversationId, message_id: MessageId) {
        self.conversations.entry(id).or_default().start(message_id);
    }

    fn update(&mut self, id: ConversationId, change: impl FnOnce(&mut ConversationActivity)) {
        if let Some(activity) = self.conversations.get_mut(&id) {
            change(activity);
            if activity.mark().is_none() {
                self.conversations.remove(&id);
            }
        }
    }

    /// Takes over what another window knows about conversations. Its Arena result stays there,
    /// because this window may not have the run it belongs to.
    pub(crate) fn copy_conversations(&mut self, other: &Self) {
        self.conversations.clone_from(&other.conversations);
    }

    /// Forgets which replies run, for a window that missed events and may never hear that they
    /// ended. The next text of a running reply marks it again. Tools that wait are kept: a mark
    /// too many is better than a tool that waits unnoticed.
    pub(crate) fn forget_running(&mut self) {
        self.conversations.retain(|_, activity| {
            activity.running.clear();
            activity.mark().is_some()
        });
    }
}

fn approval_notice_key(id: ConversationId) -> String {
    format!("approval:{id}")
}

fn failure_notice_key(id: ConversationId) -> String {
    format!("reply-failed:{id}")
}

const ARENA_NOTICE_KEY: &str = "arena-failed";

impl ShaleUiState {
    /// Mark for a conversation's sidebar row.
    #[must_use]
    pub fn conversation_mark(&self, id: ConversationId) -> Option<ActivityMark> {
        let tracked = self
            .activity
            .conversations
            .get(&id)
            .and_then(ConversationActivity::mark);
        let is_active = self.active_conversation_id() == Some(id);
        tracked.max((is_active && self.is_streaming()).then_some(ActivityMark::Running))
    }

    /// Mark for the Arena mode button. `None` while this window shows the Arena.
    #[must_use]
    pub fn arena_mark(&self) -> Option<ActivityMark> {
        if self.mode == AppMode::Arena {
            return None;
        }
        let is_running = self
            .arena_session
            .as_ref()
            .is_some_and(|session| session.columns.iter().any(|c| c.status.is_in_progress()));
        if is_running {
            Some(ActivityMark::Running)
        } else {
            self.activity.arena.map(Outcome::mark)
        }
    }

    /// Most urgent mark in a folder. Shown while the folder is collapsed and hides its rows.
    #[must_use]
    pub fn folder_mark(&self, folder_id: FolderId) -> Option<ActivityMark> {
        if self.activity.conversations.is_empty() {
            return None;
        }
        self.activity
            .conversations
            .keys()
            .copied()
            .chain(self.active_conversation_id())
            .filter(|id| self.is_listed_in_folder(*id, folder_id))
            .filter_map(|id| self.conversation_mark(id))
            .max()
    }

    /// Number of conversations per mark, most urgent first, without marks that do not occur.
    #[must_use]
    pub fn mark_counts(&self) -> Vec<(ActivityMark, usize)> {
        let marks: Vec<ActivityMark> = self
            .activity
            .conversations
            .values()
            .filter_map(ConversationActivity::mark)
            .collect();
        ActivityMark::ALL_BY_URGENCY
            .into_iter()
            .map(|mark| (mark, marks.iter().filter(|m| **m == mark).count()))
            .filter(|(_, count)| *count > 0)
            .collect()
    }

    pub(crate) fn has_mark(&self, source: ActivitySource) -> bool {
        match source {
            ActivitySource::Conversation(id) => self.conversation_mark(id).is_some(),
            // Not `arena_mark`, which hides the result while this window shows the Arena.
            ActivitySource::Arena => self.activity.arena.is_some(),
        }
    }

    /// Message holding the oldest tool call of `id` that waits for a decision.
    pub(crate) fn waiting_approval_message(&self, id: ConversationId) -> Option<MessageId> {
        let activity = self.activity.conversations.get(&id)?;
        activity.waiting.first().map(|(message_id, _)| *message_id)
    }

    /// What this window shows, whether or not it is in front.
    pub(crate) fn shown_source(&self) -> Option<ActivitySource> {
        if self.standalone_quick_ask {
            return None;
        }
        match self.mode {
            AppMode::Chat => self
                .active_conversation_id()
                .map(ActivitySource::Conversation),
            AppMode::Arena => Some(ActivitySource::Arena),
            AppMode::Settings => None,
        }
    }

    /// What the user is looking at in this window.
    pub(crate) fn watched_source(&self) -> Option<ActivitySource> {
        self.shown_source().filter(|_| !self.window_inactive)
    }

    pub(crate) fn has_unseen(&self, source: ActivitySource) -> bool {
        match source {
            ActivitySource::Conversation(id) => self
                .activity
                .conversations
                .get(&id)
                .is_some_and(|activity| activity.unseen.is_some()),
            ActivitySource::Arena => self.activity.arena.is_some(),
        }
    }

    /// Removes the mark and the notices of something that the user is now looking at. A tool that
    /// waits keeps its mark until it is decided.
    pub(crate) fn mark_seen(&mut self, source: ActivitySource) {
        match source {
            ActivitySource::Conversation(id) => {
                self.activity.update(id, |activity| activity.unseen = None);
                if !self.notifications.is_empty() {
                    self.drop_notice(&approval_notice_key(id));
                    self.drop_notice(&failure_notice_key(id));
                }
            }
            ActivitySource::Arena => {
                self.activity.arena = None;
                self.drop_notice(ARENA_NOTICE_KEY);
            }
        }
    }

    fn drop_notice(&mut self, key: &str) {
        self.notifications.retain(|t| t.key.as_deref() != Some(key));
    }

    fn drop_decided_approval_notice(&mut self, id: ConversationId) {
        if self.waiting_approval_message(id).is_none() {
            self.drop_notice(&approval_notice_key(id));
        }
    }

    /// Records how a reply ended, and returns what to tell the user about it.
    pub(crate) fn track_reply_ended(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        status: &MessageStatus,
    ) -> Option<ActivityEvent> {
        let outcome = Outcome::of(status);
        if let Some(outcome) = outcome {
            let activity = self.activity.conversations.entry(conversation_id);
            activity.or_default().unseen = Some(outcome);
        }
        self.activity.update(conversation_id, |activity| {
            activity.running.retain(|id| *id != message_id);
            activity.waiting.retain(|(id, _)| *id != message_id);
        });
        self.drop_decided_approval_notice(conversation_id);
        outcome.map(|outcome| ActivityEvent::ReplyEnded {
            conversation_id,
            failed: outcome == Outcome::Failed,
        })
    }

    /// Records whether a tool call waits for a decision, and returns an event if it newly does.
    pub(crate) fn track_tool_call(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        approval: &ToolApprovalState,
    ) -> Option<ActivityEvent> {
        if *approval != ToolApprovalState::Pending {
            self.activity.update(conversation_id, |activity| {
                activity.waiting.retain(|(_, id)| *id != tool_call_id);
            });
            self.drop_decided_approval_notice(conversation_id);
            return None;
        }
        let activity = self.activity.conversations.entry(conversation_id);
        let waiting = &mut activity.or_default().waiting;
        if waiting.iter().any(|(_, id)| *id == tool_call_id) {
            return None;
        }
        waiting.push((message_id, tool_call_id));
        Some(ActivityEvent::ApprovalRequested(conversation_id))
    }

    /// Takes over the state of a loaded conversation, also one that another window asked for.
    /// A regenerated reply is announced only by such a load, and a window that missed events
    /// recovers here.
    pub(crate) fn track_loaded_tree(&mut self, tree: &ConversationTree) {
        let id = tree.conversation().id;
        let mut running = Vec::new();
        let mut waiting = Vec::new();
        for message in tree.all_messages().filter(|m| m.status.is_in_progress()) {
            running.push(message.id);
            waiting.extend(
                message
                    .tool_calls
                    .iter()
                    .filter(|call| call.approval == ToolApprovalState::Pending)
                    .map(|call| (message.id, call.id)),
            );
        }
        if !running.is_empty() {
            self.activity.conversations.entry(id).or_default();
        }
        self.activity.update(id, |activity| {
            for message_id in &running {
                activity.start(*message_id);
            }
            activity.running = running;
            activity.waiting = waiting;
        });
        self.drop_decided_approval_notice(id);
    }

    pub(crate) fn forget_conversation_activity(&mut self, id: ConversationId) {
        self.activity.conversations.remove(&id);
        self.drop_notice(&approval_notice_key(id));
        self.drop_notice(&failure_notice_key(id));
    }

    /// Records the result of the Arena run once no column is still generating.
    pub(crate) fn track_arena_column_ended(&mut self) -> Option<ActivityEvent> {
        let session = self.arena_session.as_ref()?;
        if session.columns.iter().any(|c| c.status.is_in_progress()) {
            return None;
        }
        let outcomes = || {
            session
                .columns
                .iter()
                .filter_map(|c| Outcome::of(&c.status))
        };
        let failed = outcomes().any(|outcome| outcome == Outcome::Failed);
        // Without any outcome the user stopped every column.
        outcomes().next()?;
        self.activity.arena = Some(if failed {
            Outcome::Failed
        } else {
            Outcome::Finished
        });
        Some(ActivityEvent::ArenaEnded { failed })
    }

    fn quoted_title(&self, id: ConversationId) -> String {
        self.conversations.iter().find(|c| c.id == id).map_or_else(
            || "another chat".to_owned(),
            |c| format!("\u{201c}{}\u{201d}", c.title),
        )
    }

    /// Shows the error of a failed reply when this window is viewing something else; the active
    /// conversation already renders the error and its recovery actions inline.
    pub(crate) fn push_reply_error(&mut self, id: ConversationId, error: String) {
        let source = ActivitySource::Conversation(id);
        if self.shown_source() == Some(source) {
            self.announce_error(format!("Stream error: {error}"));
            return;
        }
        let title = format!("Stream error in {}", self.quoted_title(id));
        self.push_linked_notice(
            failure_notice_key(id),
            NotificationLevel::Error,
            title,
            error,
            source,
        );
    }

    /// Shows the one in-app notice for `event`, if it needs one. A finished reply gets only its
    /// mark, and the error of a failed reply is shown by [`Self::push_reply_error`].
    pub(crate) fn push_activity_notice(&mut self, event: ActivityEvent) {
        match event {
            ActivityEvent::ApprovalRequested(id) => {
                // No tool name or arguments: the card in the conversation shows both in full,
                // and only there can the user decide.
                let message = format!(
                    "A tool in {} waits for your decision.",
                    self.quoted_title(id)
                );
                self.push_linked_notice(
                    approval_notice_key(id),
                    NotificationLevel::Warning,
                    "Approval needed".to_owned(),
                    message,
                    event.source(),
                );
            }
            ActivityEvent::ArenaEnded { failed: true } => {
                let blind_order = self
                    .is_arena_blind_hidden()
                    .then(|| self.arena_display_order());
                if let Some((title, message)) = self
                    .arena_session
                    .as_ref()
                    .map(|session| arena_failure_text(session, blind_order.as_deref()))
                {
                    self.push_linked_notice(
                        ARENA_NOTICE_KEY.to_owned(),
                        NotificationLevel::Error,
                        title,
                        message,
                        event.source(),
                    );
                }
            }
            ActivityEvent::ArenaEnded { failed: false } | ActivityEvent::ReplyEnded { .. } => {}
        }
    }

    /// Logs, announces and shows a toast that leads to `opens`, in place of the one with the same
    /// key.
    /// Lets a toast that the app gave this window lead to `id`, which the window does not show.
    pub fn link_notice(&mut self, toast_id: u64, id: ConversationId) {
        if let Some(toast) = self.notifications.iter_mut().find(|t| t.id == toast_id) {
            toast.key = Some(failure_notice_key(id));
            toast.opens = Some(ActivitySource::Conversation(id));
        }
    }

    fn push_linked_notice(
        &mut self,
        key: String,
        level: NotificationLevel,
        title: String,
        message: String,
        opens: ActivitySource,
    ) {
        self.drop_notice(&key);
        self.push_notification(level, title, message);
        if let Some(toast) = self.notifications.last_mut() {
            toast.key = Some(key);
            toast.opens = Some(opens);
        }
    }
}

impl ToastMessage {
    /// Label of the button that leads to [`Self::opens`].
    pub(crate) fn open_label(&self) -> Option<&'static str> {
        Some(match self.opens? {
            // The button only opens the conversation. It must not read like an approval.
            ActivitySource::Conversation(_) if self.level == NotificationLevel::Warning => "Review",
            ActivitySource::Conversation(_) => "Open chat",
            ActivitySource::Arena => "Open Arena",
        })
    }
}

fn arena_failure_text(
    session: &ArenaSession,
    blind_display_order: Option<&[usize]>,
) -> (String, String) {
    let failures: Vec<String> = if let Some(order) = blind_display_order {
        order
            .iter()
            .enumerate()
            .filter_map(|(display_pos, &col_idx)| {
                let column = session.columns.get(col_idx)?;
                matches!(&column.status, MessageStatus::Error(_)).then(|| {
                    format!(
                        "{}: Request failed. Reveal models to inspect provider error details.",
                        crate::state::blind_model_label(display_pos)
                    )
                })
            })
            .collect()
    } else {
        session
            .columns
            .iter()
            .filter_map(|column| match &column.status {
                MessageStatus::Error(error) => {
                    let line = error.lines().next().unwrap_or_default().trim();
                    let mut short: String = line.chars().take(MAX_ARENA_ERROR_CHARS).collect();
                    if short.len() < line.len() {
                        short.push('…');
                    }
                    Some(format!("{}: {short}", column.model_id))
                }
                _ => None,
            })
            .collect()
    };
    let title = format!(
        "Arena: {} of {} models failed",
        failures.len(),
        session.columns.len()
    );
    (title, failures.join("\n"))
}

#[cfg(test)]
mod tests {
    use shale_core::{
        ArenaColumn, Conversation, CoreEvent, Message, ModelParams, ProviderKind, ToolCallRecord,
    };

    use super::*;

    fn streaming_reply(conversation_id: ConversationId) -> Message {
        Message::assistant(
            conversation_id,
            None,
            ProviderKind::Ollama,
            "test-model",
            "",
            MessageStatus::Streaming,
        )
    }

    /// A state that shows one conversation while a reply runs in another one.
    fn state_with_background_reply() -> (ShaleUiState, ConversationId, MessageId) {
        let mut state = ShaleUiState::default();
        state.active_tree = Some(ConversationTree::new(Conversation::new("Open")));
        let other = Conversation::new("Other");
        let reply = streaming_reply(other.id);
        let message_id = reply.id;
        let _ = state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: other.id,
            message: Box::new(reply),
        });
        (state, other.id, message_id)
    }

    fn finish(
        state: &mut ShaleUiState,
        conversation_id: ConversationId,
        message_id: MessageId,
        status: MessageStatus,
    ) -> Option<ActivityEvent> {
        state
            .apply_core_event(CoreEvent::StreamFinished {
                pricing: None,
                conversation_id,
                message_id,
                usage: None,
                latency: None,
                status,
            })
            .activity
    }

    #[test]
    fn background_reply_is_marked_while_it_runs_and_after_it_ends() {
        for (status, mark) in [
            (MessageStatus::Complete, Some(ActivityMark::New)),
            (
                MessageStatus::Error("HTTP 500".into()),
                Some(ActivityMark::Failed),
            ),
            // The user stopped it, so there is no news.
            (MessageStatus::Cancelled, None),
        ] {
            let (mut state, id, message_id) = state_with_background_reply();
            assert_eq!(state.conversation_mark(id), Some(ActivityMark::Running));
            let event = finish(&mut state, id, message_id, status);
            assert_eq!(event.is_some(), mark.is_some());
            assert_eq!(state.conversation_mark(id), mark);
            state.mark_seen(ActivitySource::Conversation(id));
            assert_eq!(state.conversation_mark(id), None);
            assert!(state.activity.conversations.is_empty());
        }
    }

    #[test]
    fn background_error_names_the_conversation_and_opening_it_removes_the_toast() {
        let (mut state, id, message_id) = state_with_background_reply();
        let _ = state.apply_core_event(CoreEvent::StreamError {
            conversation_id: id,
            message_id,
            error: "HTTP 500".into(),
            usage: None,
            error_kind: None,
        });
        assert_eq!(state.conversation_mark(id), Some(ActivityMark::Failed));
        let toast = &state.notifications[0];
        assert_eq!(toast.title, "Stream error in another chat");
        assert_eq!(toast.opens, Some(ActivitySource::Conversation(id)));
        state.mark_seen(ActivitySource::Conversation(id));
        assert!(state.notifications.is_empty());
    }

    #[test]
    fn approval_mark_stays_until_the_tool_is_decided() {
        let (mut state, id, message_id) = state_with_background_reply();
        let mut call = ToolCallRecord::pending("files", "delete", serde_json::json!({"p": "x"}));
        let request = |call: &ToolCallRecord| CoreEvent::ToolApprovalRequested {
            conversation_id: id,
            message_id,
            tool_call: call.clone(),
        };
        let effect = state.apply_core_event(request(&call));
        assert_eq!(effect.activity, Some(ActivityEvent::ApprovalRequested(id)));
        assert_eq!(state.apply_core_event(request(&call)).activity, None);
        state.push_activity_notice(ActivityEvent::ApprovalRequested(id));

        state.mark_seen(ActivitySource::Conversation(id));
        assert_eq!(
            state.conversation_mark(id),
            Some(ActivityMark::NeedsApproval),
            "looking at the chat does not decide the tool"
        );

        state.push_activity_notice(ActivityEvent::ApprovalRequested(id));
        call.approval = ToolApprovalState::Approved;
        let _ = state.apply_core_event(CoreEvent::ToolCallUpdated {
            conversation_id: id,
            message_id,
            tool_call: call,
        });
        assert_eq!(state.conversation_mark(id), Some(ActivityMark::Running));
        assert!(state.notifications.is_empty());
    }

    #[test]
    fn load_for_another_window_marks_a_regenerated_reply_and_repairs_missed_events() {
        let mut state = ShaleUiState::default();
        state.multi_window_scoped = true;
        let conversation = Conversation::new("Other");
        let id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let message_id = tree.insert_message(streaming_reply(id)).unwrap();
        let load = |tree: &ConversationTree| CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        };
        let _ = state.apply_core_event(load(&tree));
        assert!(state.active_tree.is_none());
        assert_eq!(state.conversation_mark(id), Some(ActivityMark::Running));

        tree.get_mut(message_id).unwrap().status = MessageStatus::Complete;
        let _ = state.apply_core_event(load(&tree));
        assert_eq!(state.conversation_mark(id), None);
    }

    #[test]
    fn deleting_a_conversation_removes_its_mark_and_notice() {
        let (mut state, id, _) = state_with_background_reply();
        state.push_activity_notice(ActivityEvent::ApprovalRequested(id));
        let _ = state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: id,
        });
        assert_eq!(state.conversation_mark(id), None);
        assert!(state.notifications.is_empty());
    }

    #[test]
    fn arena_reports_once_when_the_last_column_ends() {
        let column = |model| ArenaColumn::new(ProviderKind::OpenAi, model, ModelParams::default());
        let session = ArenaSession::new("Compare", vec![column("a"), column("b")]).unwrap();
        let session_id = session.id;
        let mut state = ShaleUiState::default();
        let _ = state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(session),
        });
        assert_eq!(state.arena_mark(), None, "the Arena is on screen");
        state.mode = AppMode::Chat;
        assert_eq!(state.arena_mark(), Some(ActivityMark::Running));

        let mut end = |column_index, status| {
            let effect = state.apply_core_event(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                pricing: None,
                status,
                error_kind: None,
            });
            effect.activity
        };
        assert_eq!(
            end(0, MessageStatus::Error("HTTP 429\ndetails".into())),
            None
        );
        let event = end(1, MessageStatus::Complete).expect("run ended");
        assert_eq!(event, ActivityEvent::ArenaEnded { failed: true });
        assert_eq!(state.arena_mark(), Some(ActivityMark::Failed));
        state.push_activity_notice(event);
        assert_eq!(state.notifications[0].title, "Arena: 1 of 2 models failed");
        assert_eq!(state.notifications[0].message, "a: HTTP 429");
    }

    #[test]
    fn arena_failure_toast_redacts_identities_and_errors_in_blind_mode() {
        let cols = vec![
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
        ];
        let (session, order) = (0..64)
            .find_map(|_| {
                let s = ArenaSession::new("Compare blind errors", cols.clone()).unwrap();
                let ord = crate::state::shuffled_arena_order(s.id, 3);
                (ord != vec![0, 1, 2]).then_some((s, ord))
            })
            .expect("should find a non-identity shuffled session order");
        let session_id = session.id;
        let failed_pos = 1;
        let failed_col = order[failed_pos];
        let mut state = ShaleUiState::default();
        state.arena_blind_mode = true;
        let _ = state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(session),
        });
        state.mode = AppMode::Chat;

        let mut last_event = None;
        for col_idx in 0..3 {
            let status = if col_idx == failed_col {
                MessageStatus::Error(
                    "Missing API key for Anthropic (claude-sonnet-4-20250514)".into(),
                )
            } else {
                MessageStatus::Complete
            };
            last_event = state
                .apply_core_event(CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: col_idx,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status,
                    error_kind: None,
                })
                .activity;
        }
        let event = last_event.expect("run ended");
        assert_eq!(event, ActivityEvent::ArenaEnded { failed: true });
        state.push_activity_notice(event);

        assert_eq!(state.notifications[0].title, "Arena: 1 of 3 models failed");
        let msg = &state.notifications[0].message;
        assert_eq!(
            msg,
            &format!(
                "{}: Request failed. Reveal models to inspect provider error details.",
                crate::state::blind_model_label(failed_pos)
            )
        );
        let lower = msg.to_ascii_lowercase();
        for leak in [
            "anthropic",
            "claude",
            "openai",
            "gpt",
            "google",
            "gemini",
            "missing api key",
        ] {
            assert!(
                !lower.contains(leak),
                "blind toast leaked {leak:?} in {msg:?}"
            );
        }
    }

    #[test]
    fn notification_tags_round_trip() {
        for source in [
            ActivitySource::Arena,
            ActivitySource::Conversation(ConversationId::new()),
        ] {
            let tag = source.notification_tag();
            assert_eq!(ActivitySource::from_notification_tag(&tag), Some(source));
        }
        assert_eq!(ActivitySource::from_notification_tag("other/arena"), None);
    }
}
