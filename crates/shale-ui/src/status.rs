//! Status feedback that outlives a frame: screen reader announcements and the recent
//! notifications log.
//!
//! The root view renders one polite and one assertive live region from the two
//! [`AnnouncementQueue`]s held here. Assistive technology speaks a region when its text changes,
//! so only discrete events (a reply starting or ending, a toast, a copy) may write to them;
//! writing streamed text would read every token aloud.
//!
//! Many events can arrive between two frames, and only the text of a drawn frame is spoken. Each
//! queue therefore collects texts until its region is next drawn, then speaks them together.

use std::cmp::Reverse;

use chrono::{DateTime, Utc};
use shale_core::{MessageId, MessageStatus, NotificationLevel};

use crate::state::ShaleUiState;

/// Maximum number of entries retained in [`ShaleUiState::notification_log`].
pub const MAX_NOTIFICATION_LOG_ENTRIES: usize = 50;

/// Maximum number of texts one live region speaks at once. A long burst would keep the user
/// listening to stale news, so the rest is only counted. Toasts stay in the notification log.
const MAX_QUEUED_ANNOUNCEMENTS: usize = 5;

/// What an announcement is about, from least to most important.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AnnouncementKind {
    /// A position that is out of date as soon as the next one arrives, such as the find counter.
    Counter,
    Status,
    /// A warning or an error.
    Problem,
}

/// Texts waiting for, and the text shown in, one screen reader live region.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnouncementQueue {
    /// Oldest first.
    waiting: Vec<(AnnouncementKind, String)>,
    /// Number of texts dropped from `waiting` because of the limit.
    skipped: usize,
    region_text: String,
}

impl AnnouncementQueue {
    fn push(&mut self, kind: AnnouncementKind, text: String) {
        // Saying the same thing twice in one breath, or an outdated counter, helps nobody.
        self.waiting.retain(|(waiting_kind, waiting_text)| {
            *waiting_text != text && !(kind == AnnouncementKind::Counter && *waiting_kind == kind)
        });
        self.waiting.push((kind, text));
        if self.waiting.len() > MAX_QUEUED_ANNOUNCEMENTS
            && let Some(ix) = (0..self.waiting.len()).min_by_key(|ix| self.waiting[*ix].0)
        {
            // `min_by_key` returns the first minimum: the oldest of the least important texts.
            self.waiting.remove(ix);
            self.skipped += 1;
        }
    }

    /// Moves everything waiting into the region, most important first. Returns `false` if nothing
    /// was waiting, which leaves the region as it is.
    fn speak(&mut self) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.sort_by_key(|(kind, _)| Reverse(*kind));
        let mut parts: Vec<String> = waiting.into_iter().map(|(_, part)| part).collect();
        let skipped = std::mem::take(&mut self.skipped);
        if skipped > 0 {
            parts.push(format!("And {skipped} more"));
        }
        let mut text = String::new();
        for part in &parts {
            if !text.is_empty() {
                // A sentence end makes the screen reader pause between two announcements.
                text.push_str(if text.ends_with(['.', '!', '?', '…']) {
                    " "
                } else {
                    ". "
                });
            }
            text.push_str(part);
        }
        // Platforms only speak a region whose text changed, so copying two messages in a row would
        // say "Copied" once. An unspoken trailing no-break space makes each repetition a change.
        if self.region_text == text {
            text.push('\u{a0}');
        }
        self.region_text = text;
        true
    }

    /// Text to put in the live region.
    #[must_use]
    pub fn region_text(&self) -> &str {
        &self.region_text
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
        self.polite_announcements
            .push(AnnouncementKind::Status, text.into());
    }

    /// Announces `text` immediately, interrupting current speech. Reserved for errors.
    pub fn announce_error(&mut self, text: impl Into<String>) {
        self.assertive_announcements
            .push(AnnouncementKind::Problem, text.into());
    }

    /// Hands waiting announcements to the live regions. Call once per frame, before drawing them.
    ///
    /// An error interrupts current speech, so polite texts wait for the frame after it instead of
    /// being cut off. Returns `true` if they do, and another frame is needed.
    pub(crate) fn speak_announcements(&mut self) -> bool {
        if self.assertive_announcements.speak() {
            return !self.polite_announcements.waiting.is_empty();
        }
        self.polite_announcements.speak();
        false
    }

    /// Announces a toast, unless another window speaks for this one.
    pub(crate) fn announce_toast(&mut self, level: NotificationLevel, title: &str, message: &str) {
        if self.toasts_announced_elsewhere {
            return;
        }
        let spoken = format!("{title}: {message}");
        match level {
            NotificationLevel::Error => self.announce_error(spoken),
            NotificationLevel::Warning => self
                .polite_announcements
                .push(AnnouncementKind::Problem, spoken),
            NotificationLevel::Info | NotificationLevel::Success => self.announce(spoken),
        }
    }

    /// Logs and announces a notification that is being shown as a toast.
    pub(crate) fn record_notification(
        &mut self,
        level: NotificationLevel,
        title: &str,
        message: &str,
    ) {
        self.announce_toast(level, title, message);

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

    /// Announces that a reply began, once while it runs, so it is safe to call for every streamed
    /// delta, also when the user switches between conversations that are both generating.
    /// Regenerated and branched replies arrive in a whole-conversation load, which makes their
    /// first delta the earliest reliable start signal.
    pub(crate) fn announce_reply_started(&mut self, message_id: MessageId) {
        if !self.announced_reply_ids.insert(message_id) {
            return;
        }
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
        let text = if total == 0 {
            "No matches".to_owned()
        } else {
            let current = self.in_chat_find_current.min(total - 1) + 1;
            format!("Match {current} of {total}")
        };
        self.polite_announcements
            .push(AnnouncementKind::Counter, text);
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

    /// Draws a frame and returns the texts of the polite and the assertive region.
    fn draw(state: &mut ShaleUiState) -> (String, String) {
        state.speak_announcements();
        (
            state.polite_announcements.region_text().to_owned(),
            state.assertive_announcements.region_text().to_owned(),
        )
    }

    fn delta(
        state: &mut ShaleUiState,
        conversation_id: ConversationId,
        message_id: MessageId,
        text: &str,
    ) {
        let _ = state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta: text.into(),
            reasoning_delta: None,
        });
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
        assert_eq!(draw(&mut state).0, "Response started — test-model");

        for token in ["alpha ", "beta ", "gamma"] {
            delta(&mut state, conversation_id, message_id, token);
            assert_eq!(draw(&mut state).0, "Response started — test-model");
        }

        finish(
            &mut state,
            conversation_id,
            message_id,
            MessageStatus::Complete,
        );
        assert_eq!(
            draw(&mut state),
            ("Response complete — test-model".to_owned(), String::new())
        );
    }

    #[test]
    fn switching_between_running_replies_announces_each_start_once() {
        let (mut state, first_id, first_reply) = state_with_streaming_reply();
        let first_tree = state.active_tree.clone().expect("active tree");
        let (other, second_id, second_reply) = state_with_streaming_reply();
        let second_tree = other.active_tree.expect("active tree");
        assert_eq!(draw(&mut state).0, "Response started — test-model");

        let load = |state: &mut ShaleUiState, tree: &ConversationTree| {
            let _ = state.apply_core_event(CoreEvent::ConversationLoaded {
                tree: Box::new(tree.clone()),
            });
        };
        load(&mut state, &second_tree);
        delta(&mut state, second_id, second_reply, "b");
        // The second start is a repetition of the same text, hence the marker.
        assert_eq!(draw(&mut state).0, "Response started — test-model\u{a0}");

        for _ in 0..2 {
            load(&mut state, &first_tree);
            delta(&mut state, first_id, first_reply, "a");
            load(&mut state, &second_tree);
            delta(&mut state, second_id, second_reply, "b");
        }
        assert!(!state.polite_announcements.speak(), "nothing new to say");

        // Replies are forgotten when they end, also in a conversation that is not open.
        finish(&mut state, first_id, first_reply, MessageStatus::Complete);
        let _ = state.apply_core_event(CoreEvent::StreamError {
            conversation_id: second_id,
            message_id: second_reply,
            error: "HTTP 500".into(),
        });
        assert!(state.announced_reply_ids.is_empty());
    }

    #[test]
    fn reply_loaded_mid_stream_is_announced_at_its_first_delta() {
        let (loaded, conversation_id, message_id) = state_with_streaming_reply();
        let mut state = ShaleUiState::default();
        let _ = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(loaded.active_tree.expect("active tree")),
        });
        assert_eq!(draw(&mut state).0, "");
        delta(&mut state, conversation_id, message_id, "hi");
        assert_eq!(draw(&mut state).0, "Response started — test-model");
    }

    #[test]
    fn stopped_and_failed_replies_are_announced() {
        let (mut state, conversation_id, message_id) = state_with_streaming_reply();
        draw(&mut state);
        finish(
            &mut state,
            conversation_id,
            message_id,
            MessageStatus::Cancelled,
        );
        assert_eq!(draw(&mut state).0, "Response stopped — test-model");

        let _ = state.apply_core_event(CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: "HTTP 401".into(),
        });
        assert_eq!(draw(&mut state).1, "Stream error: HTTP 401");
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
        assert_eq!(draw(&mut state).0, "Arena started: 4 models responding");

        let mut finish_column = |column_index: usize, status: MessageStatus| {
            let _ = state.apply_core_event(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                status,
            });
            draw(&mut state).0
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
        assert_eq!(
            draw(&mut state),
            ("Saved: Settings saved".to_owned(), String::new())
        );

        state.push_notification(NotificationLevel::Error, "Export failed", "Disk full");
        assert_eq!(
            draw(&mut state),
            (
                "Saved: Settings saved".to_owned(),
                "Export failed: Disk full".to_owned()
            )
        );
    }

    #[test]
    fn announcements_before_the_same_frame_are_all_spoken_most_important_first() {
        let mut state = ShaleUiState::default();
        state.announce("Copied");
        for file in ["a.bin", "b.bin", "c.bin"] {
            state.push_notification(
                NotificationLevel::Warning,
                "Attachment Skipped",
                format!("Cannot read {file}."),
            );
        }
        assert_eq!(
            draw(&mut state).0,
            "Attachment Skipped: Cannot read a.bin. Attachment Skipped: Cannot read b.bin. \
             Attachment Skipped: Cannot read c.bin. Copied"
        );
    }

    #[test]
    fn polite_announcements_wait_for_the_frame_after_an_error() {
        let mut state = ShaleUiState::default();
        state.announce("Copied");
        state.announce_error("Disk full");
        assert!(state.speak_announcements(), "another frame is needed");
        assert_eq!(state.assertive_announcements.region_text(), "Disk full");
        assert_eq!(state.polite_announcements.region_text(), "");
        assert!(!state.speak_announcements());
        assert_eq!(state.polite_announcements.region_text(), "Copied");
    }

    #[test]
    fn long_bursts_drop_the_oldest_of_the_least_important_announcements() {
        let mut state = ShaleUiState::default();
        state.push_notification(NotificationLevel::Warning, "Budget", "80% used");
        for ix in 0..MAX_QUEUED_ANNOUNCEMENTS + 1 {
            state.announce(format!("Notice {ix}"));
        }
        assert_eq!(
            draw(&mut state).0,
            "Budget: 80% used. Notice 2. Notice 3. Notice 4. Notice 5. And 2 more"
        );

        state.announce("Copied");
        assert_eq!(
            draw(&mut state).0,
            "Copied",
            "the skipped count starts over"
        );
    }

    #[test]
    fn only_the_latest_find_position_is_announced() {
        let mut state = ShaleUiState::default();
        state.announce("Copied");
        state.in_chat_find_query = "word".into();
        state.announce_in_chat_find_counter();
        state
            .polite_announcements
            .push(AnnouncementKind::Counter, "Match 1 of 2".into());
        assert_eq!(draw(&mut state).0, "Copied. Match 1 of 2");
    }

    #[test]
    fn repeating_the_same_text_still_changes_the_region() {
        let mut state = ShaleUiState::default();
        let mut previous = draw(&mut state).0;
        for _ in 0..3 {
            state.announce("Copied");
            let current = draw(&mut state).0;
            assert_ne!(current, previous);
            assert_eq!(current.trim_end_matches('\u{a0}'), "Copied");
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
