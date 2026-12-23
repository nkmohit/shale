//! Status feedback that outlives a frame: screen reader announcements and the recent
//! notifications log.
//!
//! The root view renders one polite and one assertive live region from the two
//! [`Announcement`]s held here. Assistive technology speaks a region when its text changes, so
//! only discrete events (a reply starting or ending, a toast, a copy) may write to them; writing
//! streamed text would read every token aloud.

use chrono::{DateTime, Utc};
use shale_core::{MessageId, MessageStatus, NotificationLevel};

use crate::state::ShaleUiState;

/// Maximum number of entries retained in [`ShaleUiState::notification_log`].
pub const MAX_NOTIFICATION_LOG_ENTRIES: usize = 50;

/// Latest text for one screen reader live region.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Announcement {
    text: String,
    /// Flips each time the same text is announced again, see [`Self::region_text`].
    repeated: bool,
}

impl Announcement {
    fn set(&mut self, text: String) {
        self.repeated = self.text == text && !self.repeated;
        self.text = text;
    }

    /// The announced text, without the repetition marker.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Text to put in the live region.
    ///
    /// Platforms only speak a region whose text changed, so copying two messages in a row would
    /// say "Copied" once. An unspoken trailing no-break space makes each repetition a change.
    #[must_use]
    pub fn region_text(&self) -> String {
        if self.repeated {
            format!("{}\u{a0}", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// One entry in the recent notifications list. Kept in memory only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationLogEntry {
    pub level: NotificationLevel,
    pub title: String,
    pub message: String,
    /// Number of consecutive identical occurrences.
    pub count: usize,
    /// Time of the latest occurrence.
    pub at: DateTime<Utc>,
}

impl ShaleUiState {
    /// Announces `text` once the screen reader finishes what it is currently saying.
    pub fn announce(&mut self, text: impl Into<String>) {
        self.polite_announcement.set(text.into());
    }

    /// Announces `text` immediately, interrupting current speech. Reserved for errors.
    pub fn announce_error(&mut self, text: impl Into<String>) {
        self.assertive_announcement.set(text.into());
    }

    /// Logs and announces a notification that is being shown as a toast.
    pub(crate) fn record_notification(
        &mut self,
        level: NotificationLevel,
        title: &str,
        message: &str,
    ) {
        let spoken = format!("{title}: {message}");
        if level == NotificationLevel::Error {
            self.announce_error(spoken);
        } else {
            self.announce(spoken);
        }

        let now = Utc::now();
        if let Some(last) = self.notification_log.back_mut()
            && last.level == level
            && last.title == title
            && last.message == message
        {
            last.count = last.count.saturating_add(1);
            last.at = now;
            return;
        }
        if self.notification_log.len() >= MAX_NOTIFICATION_LOG_ENTRIES {
            self.notification_log.pop_front();
        }
        self.notification_log.push_back(NotificationLogEntry {
            level,
            title: title.to_owned(),
            message: message.to_owned(),
            count: 1,
            at: now,
        });
    }

    /// Announces that a reply began, at most once per message, so it is safe to call for every
    /// streamed delta. Regenerated and branched replies arrive in a whole-conversation load, which
    /// makes their first delta the earliest reliable start signal.
    pub(crate) fn announce_reply_started(&mut self, message_id: MessageId) {
        if self.announced_reply_id == Some(message_id) {
            return;
        }
        self.announced_reply_id = Some(message_id);
        let model = self.message_model_label(message_id);
        self.announce(format!("Response started — {model}"));
    }

    /// Announces how a reply in the active conversation ended.
    pub(crate) fn announce_reply_finished(&mut self, message_id: MessageId) {
        let Some(status) = self
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
            .map(|msg| msg.status.clone())
        else {
            return;
        };
        let model = self.message_model_label(message_id);
        self.announce_response_end(&status, &model);
    }

    /// Announces a terminal response status for `model`; in-progress statuses are ignored.
    pub(crate) fn announce_response_end(&mut self, status: &MessageStatus, model: &str) {
        match status {
            MessageStatus::Complete => self.announce(format!("Response complete — {model}")),
            MessageStatus::Cancelled => self.announce(format!("Response stopped — {model}")),
            MessageStatus::Error(error) => self.announce_error(format!("Stream error: {error}")),
            MessageStatus::Pending | MessageStatus::Streaming => {}
        }
    }

    /// Announces the Arena result once no column is still generating.
    pub(crate) fn announce_arena_finished(&mut self) {
        let Some(session) = &self.arena_session else {
            return;
        };
        if session.columns.iter().any(|c| c.status.is_in_progress()) {
            return;
        }
        let count = |matches: fn(&MessageStatus) -> bool| {
            session
                .columns
                .iter()
                .filter(|c| matches(&c.status))
                .count()
        };
        let finished = count(|s| matches!(s, MessageStatus::Complete));
        let failed = count(|s| matches!(s, MessageStatus::Error(_)));
        let stopped = count(|s| matches!(s, MessageStatus::Cancelled));
        let mut text = format!(
            "Arena: {finished} of {} columns finished",
            session.columns.len()
        );
        if failed > 0 {
            text.push_str(&format!(", {failed} failed"));
        }
        if stopped > 0 {
            text.push_str(&format!(", {stopped} stopped"));
        }
        self.announce(text);
    }

    /// Announces the In-Chat Find position, phrased so the "/" in the visible counter is not
    /// read out as punctuation.
    pub(crate) fn announce_in_chat_find_counter(&mut self) {
        if self.in_chat_find_query.trim().is_empty() {
            return;
        }
        let total = self.in_chat_find_matches.len();
        if total == 0 {
            self.announce("No matches");
        } else {
            let current = self.in_chat_find_current.min(total - 1) + 1;
            self.announce(format!("Match {current} of {total}"));
        }
    }

    fn message_model_label(&self, message_id: MessageId) -> String {
        let model_id = self
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
            .and_then(|msg| msg.model_id.as_deref());
        match model_id {
            Some(id) => self
                .models
                .iter()
                .find(|m| m.id == id)
                .map_or_else(|| id.to_owned(), |m| m.display_name.clone()),
            None => self.active_model_short_name(),
        }
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{
        ArenaColumn, ArenaSession, Conversation, ConversationId, ConversationTree, CoreEvent,
        Message, ModelParams, NotificationDuration, ProviderKind,
    };

    use super::*;
    use crate::state::{TOAST_ERROR_DURATION_MS, TOAST_INFO_DURATION_MS};

    fn state_with_streaming_reply() -> (ShaleUiState, ConversationId, MessageId) {
        let conversation = Conversation::new("Announcements");
        let conversation_id = conversation.id;
        let mut state = ShaleUiState::default();
        state.active_tree = Some(ConversationTree::new(conversation));
        let reply = Message::assistant(
            conversation_id,
            None,
            ProviderKind::Ollama,
            "test-model",
            "",
            MessageStatus::Streaming,
        );
        let message_id = reply.id;
        let _ = state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id,
            message: Box::new(reply),
        });
        (state, conversation_id, message_id)
    }

    fn finish(
        state: &mut ShaleUiState,
        conversation_id: ConversationId,
        message_id: MessageId,
        status: MessageStatus,
    ) {
        let _ = state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: None,
            latency: None,
            status,
        });
    }

    #[test]
    fn reply_announces_start_and_end_but_never_streamed_text() {
        let (mut state, conversation_id, message_id) = state_with_streaming_reply();
        let started = state.polite_announcement.clone();
        assert_eq!(started.text(), "Response started — test-model");

        for token in ["alpha ", "beta ", "gamma"] {
            let _ = state.apply_core_event(CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta: token.into(),
                reasoning_delta: None,
            });
            assert_eq!(state.polite_announcement, started);
        }

        finish(
            &mut state,
            conversation_id,
            message_id,
            MessageStatus::Complete,
        );
        assert_eq!(
            state.polite_announcement.text(),
            "Response complete — test-model"
        );
        assert_eq!(state.assertive_announcement.text(), "");
    }

    #[test]
    fn reply_loaded_mid_stream_is_announced_at_its_first_delta() {
        let (loaded, conversation_id, message_id) = state_with_streaming_reply();
        let mut state = ShaleUiState::default();
        let _ = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(loaded.active_tree.expect("active tree")),
        });
        assert_eq!(state.polite_announcement.text(), "");
        let _ = state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta: "hi".into(),
            reasoning_delta: None,
        });
        assert_eq!(
            state.polite_announcement.text(),
            "Response started — test-model"
        );
    }

    #[test]
    fn stopped_and_failed_replies_are_announced() {
        let (mut state, conversation_id, message_id) = state_with_streaming_reply();
        finish(
            &mut state,
            conversation_id,
            message_id,
            MessageStatus::Cancelled,
        );
        assert_eq!(
            state.polite_announcement.text(),
            "Response stopped — test-model"
        );

        let _ = state.apply_core_event(CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: "HTTP 401".into(),
        });
        assert_eq!(
            state.assertive_announcement.text(),
            "Stream error: HTTP 401"
        );
    }

    #[test]
    fn arena_announces_only_after_the_last_column() {
        let columns = (0..4)
            .map(|ix| {
                ArenaColumn::new(
                    ProviderKind::Ollama,
                    format!("model-{ix}"),
                    ModelParams::default(),
                )
            })
            .collect();
        let session = ArenaSession::new("Compare", columns).expect("valid session");
        let session_id = session.id;
        let mut state = ShaleUiState::default();
        let _ = state.apply_core_event(CoreEvent::ArenaStarted {
            session: Box::new(session),
        });
        assert_eq!(
            state.polite_announcement.text(),
            "Arena started: 4 models responding"
        );

        let mut finish_column = |column_index: usize, status: MessageStatus| {
            let _ = state.apply_core_event(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                status,
            });
            state.polite_announcement.text().to_owned()
        };
        for ix in 0..3 {
            assert_eq!(
                finish_column(ix, MessageStatus::Complete),
                "Arena started: 4 models responding"
            );
        }
        assert_eq!(
            finish_column(3, MessageStatus::Error("HTTP 500".into())),
            "Arena: 3 of 4 columns finished, 1 failed"
        );
        assert_eq!(
            finish_column(3, MessageStatus::Complete),
            "Arena: 3 of 4 columns finished, 1 failed",
            "an already finished column must not be announced again"
        );
    }

    #[test]
    fn notifications_use_the_region_matching_their_severity() {
        let mut state = ShaleUiState::default();
        state.push_notification(NotificationLevel::Success, "Saved", "Settings saved");
        assert_eq!(state.polite_announcement.text(), "Saved: Settings saved");
        assert_eq!(state.assertive_announcement.text(), "");

        state.push_notification(NotificationLevel::Error, "Export failed", "Disk full");
        assert_eq!(
            state.assertive_announcement.text(),
            "Export failed: Disk full"
        );
        assert_eq!(state.polite_announcement.text(), "Saved: Settings saved");
    }

    #[test]
    fn repeating_the_same_text_still_changes_the_region() {
        let mut state = ShaleUiState::default();
        let mut previous = state.polite_announcement.region_text();
        for _ in 0..3 {
            state.announce("Copied");
            let current = state.polite_announcement.region_text();
            assert_ne!(current, previous);
            assert_eq!(state.polite_announcement.text(), "Copied");
            previous = current;
        }
    }

    #[test]
    fn expired_notifications_stay_in_the_bounded_log() {
        let mut state = ShaleUiState::default();
        for _ in 0..2 {
            state.push_notification(NotificationLevel::Error, "Refresh failed", "Bad URL");
        }
        assert!(state.advance_notification_timers(TOAST_ERROR_DURATION_MS));
        assert!(state.notifications.is_empty());
        assert_eq!(state.notification_log.len(), 1);
        assert_eq!(state.notification_log[0].message, "Bad URL");
        assert_eq!(state.notification_log[0].count, 2);

        for ix in 0..MAX_NOTIFICATION_LOG_ENTRIES {
            state.push_notification(NotificationLevel::Info, "Notice", format!("#{ix}"));
        }
        assert_eq!(state.notification_log.len(), MAX_NOTIFICATION_LOG_ENTRIES);
        assert_eq!(state.notification_log[0].message, "#0");
    }

    #[test]
    fn notification_duration_preference_scales_or_disables_timers() {
        let mut state = ShaleUiState::default();
        state.notification_duration = NotificationDuration::Extended;
        state.push_notification(NotificationLevel::Info, "Saved", "One");
        assert_eq!(
            state.notifications[0].remaining_ms,
            Some(TOAST_INFO_DURATION_MS * 10)
        );

        state.notification_duration = NotificationDuration::UntilDismissed;
        state.push_notification(NotificationLevel::Error, "Failed", "Two");
        state.upsert_keyed_notification(
            "job",
            NotificationLevel::Info,
            "Working",
            "Three",
            Some(1_000),
        );
        assert!(state.resolve_keyed_notification("job", NotificationLevel::Success, "Done", "Ok"));
        assert_eq!(state.notifications[1].remaining_ms, None);
        assert_eq!(state.notifications[2].remaining_ms, None);
        assert_eq!(
            state.to_preferences().notification_duration,
            NotificationDuration::UntilDismissed
        );
    }
}
