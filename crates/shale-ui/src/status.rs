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
//!
//! A text saying that an action started is only spoken while the action runs. The errors have their
//! own region and go first, so "Response started" would otherwise follow the error that ended it.

use std::cmp::Reverse;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use shale_core::{ArenaSessionId, MessageId, MessageStatus, NotificationLevel, StopReason};

use crate::i18n::Translate as _;
use crate::state::{AppMode, InspectedRequestState, InspectorTab, SettingsTab, ShaleUiState};

/// Maximum number of entries retained in [`ShaleUiState::notification_log`].
pub const MAX_NOTIFICATION_LOG_ENTRIES: usize = 50;

/// Maximum number of texts one live region speaks at once. A long burst would keep the user
/// listening to stale news, so the rest is only counted. Toasts stay in the notification log.
const MAX_QUEUED_ANNOUNCEMENTS: usize = 5;

/// A screen reader that starts later than this after an announcement was queued does not read it.
const MAX_ANNOUNCEMENT_WAIT: Duration = Duration::from_secs(10);

/// What an announcement is about, from least to most important.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AnnouncementKind {
    /// A position that is out of date as soon as the next one arrives, such as the find counter.
    Counter,
    Status,
    Warning,
    Error,
}

/// An action whose start is announced, and later its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AnnouncedAction {
    Reply(MessageId),
    /// A Quick Ask request id.
    QuickAsk(u64),
    Arena(ArenaSessionId),
    /// The key of a progress toast.
    Progress(String),
    /// An in-flight Inspector request snapshot fetch.
    RequestSnapshot {
        message_id: MessageId,
        request_seq: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Announcement {
    kind: AnnouncementKind,
    text: String,
    /// Set if the text says that this action started.
    start_of: Option<AnnouncedAction>,
    queued_at: Instant,
    /// Whether a frame has shown this error while no screen reader was running.
    seen_on_screen: bool,
}

/// Texts waiting for, and the text shown in, one screen reader live region.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnouncementQueue {
    /// Oldest first.
    waiting: Vec<Announcement>,
    /// Number of texts dropped from `waiting` because of the limit.
    skipped: usize,
    region_text: String,
}

impl AnnouncementQueue {
    fn push(&mut self, kind: AnnouncementKind, text: String, start_of: Option<AnnouncedAction>) {
        // Saying the same thing twice in one breath, or an outdated counter, helps nobody.
        self.waiting.retain(|waiting| {
            waiting.text != text && !(kind == AnnouncementKind::Counter && waiting.kind == kind)
        });
        self.waiting.push(Announcement {
            kind,
            text,
            start_of,
            queued_at: Instant::now(),
            seen_on_screen: false,
        });
        if self.waiting.len() > MAX_QUEUED_ANNOUNCEMENTS
            && let Some(ix) = (0..self.waiting.len())
                .min_by_key(|ix| (self.waiting[*ix].kind, !self.waiting[*ix].seen_on_screen))
        {
            // `min_by_key` returns the first minimum: the oldest of the least important texts.
            let dropped = self.waiting.remove(ix);
            // A start is not worth counting: its action may be over when the count is spoken.
            if dropped.start_of.is_none() {
                self.skipped += 1;
            }
        }
    }

    /// Drops texts that are too old for a screen reader that was not running when they were
    /// queued, except errors that the user has not seen on screen either.
    fn drop_stale(&mut self, now: Instant) {
        self.waiting.retain(|waiting| {
            let is_unseen_error =
                waiting.kind == AnnouncementKind::Error && !waiting.seen_on_screen;
            is_unseen_error
                || now.saturating_duration_since(waiting.queued_at) <= MAX_ANNOUNCEMENT_WAIT
        });
        if self.waiting.is_empty() {
            self.skipped = 0;
        }
    }

    /// Accounts for a frame drawn while no screen reader is running. `on_screen` tells whether the
    /// frame shows the error with the given text.
    fn draw_unheard(&mut self, on_screen: impl Fn(&str) -> bool) {
        // A screen reader reads the text that a region has when it starts, however old it is.
        self.region_text.clear();
        for waiting in &mut self.waiting {
            waiting.seen_on_screen |= on_screen(&waiting.text);
        }
        let is_unseen_error =
            |a: &Announcement| a.kind == AnnouncementKind::Error && !a.seen_on_screen;
        if !self.waiting.iter().any(is_unseen_error) {
            self.skipped = 0;
        }
    }

    /// Moves everything waiting into the region, most important first. Returns `false` if nothing
    /// was waiting, which leaves the region as it is.
    fn speak(&mut self) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.sort_by_key(|waiting| Reverse(waiting.kind));
        let mut parts: Vec<String> = waiting.into_iter().map(|waiting| waiting.text).collect();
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

fn toast_announcement(title: &str, message: &str) -> String {
    format!("{title}: {message}")
}

impl ShaleUiState {
    /// Announces `text` once the screen reader finishes what it is currently saying.
    pub fn announce(&mut self, text: impl Into<String>) {
        self.push_polite(AnnouncementKind::Status, text.into(), None);
    }

    /// Announces a rapidly changing count or position; supersedes any older waiting counter.
    pub(crate) fn announce_counter(&mut self, text: impl Into<String>) {
        self.push_polite(AnnouncementKind::Counter, text.into(), None);
    }

    /// Announces that `action` started. The text is dropped if the action ends before the text is
    /// spoken, so `action` must already count as running when the next frame is drawn.
    pub(crate) fn announce_start(&mut self, action: AnnouncedAction, text: String) {
        self.push_polite(AnnouncementKind::Status, text, Some(action));
    }

    /// Announces `text` immediately, interrupting current speech. Reserved for errors.
    pub fn announce_error(&mut self, text: impl Into<String>) {
        self.assertive_announcements
            .push(AnnouncementKind::Error, text.into(), None);
    }

    fn push_polite(
        &mut self,
        kind: AnnouncementKind,
        text: String,
        start_of: Option<AnnouncedAction>,
    ) {
        // Otherwise a start that will not be spoken could push out another text.
        self.drop_starts_of_ended_actions();
        self.polite_announcements.push(kind, text, start_of);
    }

    fn drop_starts_of_ended_actions(&mut self) {
        let mut waiting = std::mem::take(&mut self.polite_announcements.waiting);
        waiting.retain(|a| {
            a.start_of
                .as_ref()
                .is_none_or(|action| self.is_running(action))
        });
        self.polite_announcements.waiting = waiting;
    }

    fn is_running(&self, action: &AnnouncedAction) -> bool {
        match action {
            AnnouncedAction::Reply(id) => self.announced_reply_ids.contains(id),
            AnnouncedAction::QuickAsk(id) => self.quick_ask.active_request_id == Some(*id),
            AnnouncedAction::Arena(id) => self.arena_session.as_ref().is_some_and(|session| {
                session.id == *id && session.columns.iter().any(|c| c.status.is_in_progress())
            }),
            AnnouncedAction::Progress(key) => self
                .notifications
                .iter()
                .any(|toast| toast.key.as_deref() == Some(key)),
            AnnouncedAction::RequestSnapshot {
                message_id,
                request_seq,
            } => {
                self.mode == AppMode::Chat
                    && !self.inspector_collapsed
                    && self.inspector_tab == InspectorTab::Request
                    && self.effective_inspected_message_id() == Some(*message_id)
                    && matches!(
                        self.inspected_request_state,
                        InspectedRequestState::Loading {
                            message_id: id,
                            request_seq: seq,
                        } if id == *message_id && seq == *request_seq
                    )
            }
        }
    }

    /// Hands waiting announcements to the live regions. Call once per frame, before drawing them.
    ///
    /// An error interrupts current speech, so polite texts wait for the frame after it instead of
    /// being cut off. Returns `true` if they do, and another frame is needed.
    ///
    /// While no screen reader is running, texts keep waiting for a short time. One that has just
    /// started then reads what is new, but not everything that happened before.
    pub(crate) fn speak_announcements(&mut self, screen_reader_active: bool, now: Instant) -> bool {
        self.drop_starts_of_ended_actions();
        // With a screen reader running, old texts come from a covered window that drew no frames.
        // The user has not heard them yet, so they are kept.
        if !(screen_reader_active && self.screen_reader_was_active) {
            self.polite_announcements.drop_stale(now);
            self.assertive_announcements.drop_stale(now);
        }
        self.screen_reader_was_active = screen_reader_active;
        if !screen_reader_active {
            let mut errors = std::mem::take(&mut self.assertive_announcements);
            errors.draw_unheard(|text| self.is_error_on_screen(text));
            self.assertive_announcements = errors;
            self.polite_announcements.draw_unheard(|_| false);
            return false;
        }
        if self.assertive_announcements.speak() {
            return !self.polite_announcements.waiting.is_empty();
        }
        self.polite_announcements.speak();
        false
    }

    /// Whether the error announced as `text` is visible in this window. More errors than the toast
    /// stack holds may arrive before a frame, and the Quick Ask window has no toast stack.
    fn is_error_on_screen(&self, text: &str) -> bool {
        let in_toast = !self.standalone_quick_ask
            && self
                .notifications
                .iter()
                .any(|toast| toast_announcement(&toast.title, &toast.message) == text);
        let in_quick_ask = self.quick_ask_open
            && self
                .quick_ask
                .error
                .as_ref()
                .is_some_and(|error| text.ends_with(error.as_str()));
        let in_keybinding_conflict = !self.standalone_quick_ask
            && self.mode == AppMode::Settings
            && self.settings_tab == SettingsTab::Keybindings
            && (self
                .global_shortcut_conflict
                .as_deref()
                .filter(|conflict| !conflict.is_empty())
                .is_some_and(|conflict| text.contains(conflict))
                || self
                    .in_app_shortcut_conflict
                    .as_deref()
                    .filter(|conflict| !conflict.is_empty())
                    .is_some_and(|conflict| text.contains(conflict))
                || (self.global_shortcut_conflict.is_none()
                    && self
                        .saved_shortcut_problem()
                        .filter(|conflict| !conflict.is_empty())
                        .is_some_and(|conflict| text.contains(&conflict))));
        in_toast || in_quick_ask || in_keybinding_conflict
    }

    /// Announces a toast, unless another window speaks for this one.
    pub(crate) fn announce_toast(&mut self, level: NotificationLevel, title: &str, message: &str) {
        if self.toasts_announced_elsewhere {
            return;
        }
        let spoken = toast_announcement(title, message);
        match level {
            NotificationLevel::Error => self.announce_error(spoken),
            NotificationLevel::Warning => self.push_polite(AnnouncementKind::Warning, spoken, None),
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
        self.announce_start(
            AnnouncedAction::Reply(message_id),
            format!("Response started — {model}"),
        );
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
            // A toast right after this one gives the provider's reason.
            MessageStatus::EndedEarly(
                StopReason::ContentFilter { .. } | StopReason::Other { .. },
            ) => self.announce(format!("Response ended early — {model}")),
            MessageStatus::EndedEarly(reason) => {
                self.announce(format!("{} — {model}", reason.notice()));
            }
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
        let ended_early = count(|s| matches!(s, MessageStatus::EndedEarly(_)));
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
        if ended_early > 0 {
            text.push_str(&format!(", {ended_early} ended early"));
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
        self.push_polite(AnnouncementKind::Counter, text, None);
    }

    /// Announces Arena blind mode turning on or off.
    pub(crate) fn announce_arena_blind_mode(&mut self, enabled: bool) {
        let text = if enabled {
            self.language.t("a11y-arena-blind-on")
        } else {
            self.language.t("a11y-arena-blind-off")
        };
        self.announce(text);
    }

    /// Announces that hidden Arena model identities were revealed.
    pub(crate) fn announce_arena_blind_revealed(&mut self) {
        self.announce(self.language.t("a11y-arena-blind-revealed"));
    }

    /// Announces the current sidebar multi-selection count, or that selection was cleared.
    pub(crate) fn announce_sidebar_selection(&mut self) {
        let count = self.selected_conversation_ids.len();
        let text = if count == 0 {
            self.language.t("a11y-sidebar-selection-cleared")
        } else {
            self.language.t_with(
                "a11y-sidebar-selection-count",
                &[("count", (count as u64).into())],
            )
        };
        self.announce_counter(text);
    }

    /// Announces that `count` sidebar chats were archived or unarchived.
    pub(crate) fn announce_chats_archived(&mut self, count: usize, archived: bool) {
        if count == 0 {
            return;
        }
        let text = if archived {
            self.language
                .t_with("a11y-sidebar-archived", &[("count", (count as u64).into())])
        } else {
            self.language.t_with(
                "a11y-sidebar-unarchived",
                &[("count", (count as u64).into())],
            )
        };
        self.announce(text);
    }

    /// Announces that `count` sidebar chats were pinned or unpinned.
    pub(crate) fn announce_chats_pinned(&mut self, count: usize, pinned: bool) {
        if count == 0 {
            return;
        }
        let text = if pinned {
            self.language
                .t_with("a11y-sidebar-pinned", &[("count", (count as u64).into())])
        } else {
            self.language
                .t_with("a11y-sidebar-unpinned", &[("count", (count as u64).into())])
        };
        self.announce(text);
    }

    /// Announces that `count` sidebar chats were moved into `folder_name`.
    pub(crate) fn announce_chats_moved_to_folder(&mut self, count: usize, folder_name: &str) {
        if count == 0 {
            return;
        }
        let text = self.language.t_with(
            "a11y-sidebar-moved-to-folder",
            &[
                ("count", (count as u64).into()),
                ("folder", folder_name.into()),
            ],
        );
        self.announce(text);
    }

    /// Announces that `count` sidebar chats were removed from their folder.
    pub(crate) fn announce_chats_unfiled(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let text = self
            .language
            .t_with("a11y-sidebar-unfiled", &[("count", (count as u64).into())]);
        self.announce(text);
    }

    /// Announces that `tag` was added to a chat.
    pub(crate) fn announce_tag_added(&mut self, tag: &str) {
        self.announce(
            self.language
                .t_with("a11y-sidebar-tag-added", &[("tag", tag.into())]),
        );
    }

    /// Announces that `tag` was removed from a chat.
    pub(crate) fn announce_tag_removed(&mut self, tag: &str) {
        self.announce(
            self.language
                .t_with("a11y-sidebar-tag-removed", &[("tag", tag.into())]),
        );
    }

    /// Announces that the Inspector switched to `tab`.
    pub(crate) fn announce_inspector_tab(&mut self, tab: InspectorTab) {
        let text = match tab {
            InspectorTab::Overview => self.language.t("a11y-inspector-tab-overview"),
            InspectorTab::Message => self.language.t("a11y-inspector-tab-message"),
            InspectorTab::Request => self.language.t("a11y-inspector-tab-request"),
        };
        self.announce(text);
    }

    /// Announces that an Inspector request snapshot fetch started. Dropped if it finishes before
    /// the next frame renders.
    pub(crate) fn announce_inspector_request_loading(
        &mut self,
        message_id: MessageId,
        request_seq: u64,
    ) {
        let text = self
            .language
            .t("a11y-inspector-request-loading")
            .to_string();
        self.announce_start(
            AnnouncedAction::RequestSnapshot {
                message_id,
                request_seq,
            },
            text,
        );
    }

    /// Announces the outcome of an Inspector request snapshot fetch.
    pub(crate) fn announce_inspector_request_outcome(&mut self, has_snapshot: bool) {
        let text = if has_snapshot {
            self.language.t("a11y-inspector-request-loaded")
        } else {
            self.language.t("a11y-inspector-request-unavailable")
        };
        self.announce(text);
    }

    /// Announces that the global Quick Ask shortcut recorder was armed.
    pub(crate) fn announce_keybinding_recording_global(&mut self) {
        self.announce(self.language.t("a11y-keybinding-recording-global"));
    }

    /// Announces that the in-app shortcut recorder was armed for `action_label`.
    pub(crate) fn announce_keybinding_recording_action(&mut self, action_label: &str) {
        self.announce(self.language.t_with(
            "a11y-keybinding-recording-action",
            &[("action", action_label.into())],
        ));
    }

    /// Announces that shortcut recording was canceled.
    pub(crate) fn announce_keybinding_recording_canceled(&mut self) {
        self.announce(self.language.t("a11y-keybinding-recording-canceled"));
    }

    /// Announces that a new global Quick Ask shortcut was saved/submitted.
    pub(crate) fn announce_global_shortcut_saved(&mut self, shortcut_display: &str) {
        self.announce(self.language.t_with(
            "a11y-keybinding-global-saved",
            &[("shortcut", shortcut_display.into())],
        ));
    }

    /// Announces that a new in-app shortcut was saved for `action_label`.
    pub(crate) fn announce_in_app_shortcut_saved(
        &mut self,
        action_label: &str,
        shortcut_display: &str,
    ) {
        self.announce(self.language.t_with(
            "a11y-keybinding-action-saved",
            &[
                ("action", action_label.into()),
                ("shortcut", shortcut_display.into()),
            ],
        ));
    }

    /// Announces that an in-app shortcut override was reset.
    pub(crate) fn announce_in_app_shortcut_reset(&mut self, action_label: &str) {
        self.announce(self.language.t_with(
            "a11y-keybinding-action-reset",
            &[("action", action_label.into())],
        ));
    }

    /// Announces that all in-app shortcut overrides were reset to defaults.
    pub(crate) fn announce_all_in_app_shortcuts_reset(&mut self) {
        self.announce(self.language.t("a11y-keybinding-all-reset"));
    }

    /// Announces a global shortcut conflict assertively when its banner appears.
    pub(crate) fn announce_global_shortcut_conflict(&mut self, message: &str) {
        self.announce_error(self.language.t_with(
            "a11y-keybinding-global-conflict",
            &[("message", message.into())],
        ));
    }

    /// Announces an in-app shortcut conflict assertively when its banner appears.
    pub(crate) fn announce_in_app_shortcut_conflict(&mut self, message: &str) {
        self.announce_error(self.language.t_with(
            "a11y-keybinding-in-app-conflict",
            &[("message", message.into())],
        ));
    }

    /// Stops active shortcut recorders and clears transient validation conflicts while
    /// preserving live OS hotkey registration errors.
    pub(crate) fn clear_transient_keybinding_state(&mut self) {
        self.recording_global_shortcut = false;
        self.recording_in_app_action = None;
        self.in_app_shortcut_conflict = None;
        if self.global_hotkey_status.state != shale_core::GlobalHotkeyState::Error {
            self.global_shortcut_conflict = None;
        } else if self.global_hotkey_status.diagnostic.is_some() {
            self.global_shortcut_conflict = self.global_hotkey_status.diagnostic.clone();
        }
    }

    /// Announces a visible global shortcut conflict banner when the user opens
    /// Settings → Keyboard shortcuts.
    pub(crate) fn announce_visible_global_shortcut_conflict(&mut self) {
        if let Some(problem) = self
            .global_shortcut_conflict
            .clone()
            .filter(|conflict| !conflict.is_empty())
            .or_else(|| self.saved_shortcut_problem())
        {
            self.announce_global_shortcut_conflict(&problem);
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

    /// Draws a frame and returns the texts of the polite and the assertive region.
    fn draw(state: &mut ShaleUiState) -> (String, String) {
        state.speak_announcements(true, Instant::now());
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
            pricing: None,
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
            usage: None,
            error_kind: None,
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
            usage: None,
            error_kind: None,
        });
        assert_eq!(draw(&mut state).1, "Stream error: HTTP 401");
    }

    #[test]
    fn reply_that_fails_before_the_next_frame_announces_only_the_error() {
        let (mut state, conversation_id, message_id) = state_with_streaming_reply();
        let _ = state.apply_core_event(CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: "API key is not configured".into(),
            usage: None,
            error_kind: None,
        });
        let expected = (
            String::new(),
            "Stream error: API key is not configured".to_owned(),
        );
        assert_eq!(draw(&mut state), expected);
        // Polite texts follow an error one frame later.
        assert_eq!(draw(&mut state), expected);
    }

    #[test]
    fn start_waiting_behind_another_error_is_dropped_when_the_reply_fails() {
        let (mut state, conversation_id, message_id) = state_with_streaming_reply();
        state.announce_error("Disk full");
        assert_eq!(draw(&mut state), (String::new(), "Disk full".to_owned()));
        let _ = state.apply_core_event(CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: "HTTP 500".into(),
            usage: None,
            error_kind: None,
        });
        draw(&mut state);
        assert_eq!(draw(&mut state).0, "");
    }

    #[test]
    fn reply_that_completes_before_the_next_frame_announces_only_the_end() {
        let (mut state, conversation_id, message_id) = state_with_streaming_reply();
        delta(&mut state, conversation_id, message_id, "hi");
        finish(
            &mut state,
            conversation_id,
            message_id,
            MessageStatus::Complete,
        );
        for _ in 0..2 {
            assert_eq!(draw(&mut state).0, "Response complete — test-model");
        }
    }

    #[test]
    fn quick_ask_outcome_drops_its_waiting_start() {
        let started = || {
            let mut state = ShaleUiState::default();
            state.quick_ask.active_request_id = Some(7);
            state.announce_start(AnnouncedAction::QuickAsk(7), "Response started".into());
            state
        };
        let mut state = started();
        let _ = state.apply_core_event(CoreEvent::QuickAskError {
            window_id: state.window_id,
            request_id: 7,
            error: "Connection refused".into(),
            error_kind: None,
        });
        for _ in 0..2 {
            assert_eq!(
                draw(&mut state),
                (
                    String::new(),
                    "Quick Ask error: Connection refused".to_owned()
                )
            );
        }

        let mut state = started();
        let _ = state.apply_core_event(CoreEvent::QuickAskCompleted {
            pricing: None,
            window_id: state.window_id,
            request_id: 7,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        });
        assert!(draw(&mut state).0.starts_with("Response complete — "));
    }

    #[test]
    fn model_refresh_outcome_drops_its_waiting_progress() {
        let mut refreshing = ShaleUiState::default();
        let provider = refreshing
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Ollama)
            .expect("default Ollama provider");
        let provider_id = provider.id;
        let name = provider.display_name.clone();
        refreshing.upsert_keyed_notification(
            ShaleUiState::refresh_models_toast_key(provider_id),
            NotificationLevel::Info,
            "Refreshing models",
            format!("Querying {name} catalog"),
            Some(1_000),
        );
        assert_eq!(
            draw(&mut refreshing.clone()).0,
            format!("Refreshing models: Querying {name} catalog")
        );

        for level in [NotificationLevel::Warning, NotificationLevel::Error] {
            let mut state = refreshing.clone();
            let title = format!("{name} Model Refresh Failed");
            let _ = state.apply_core_event(CoreEvent::Notification {
                level,
                title: title.clone(),
                message: "Connection refused".into(),
            });
            let failure = format!("{title}: Connection refused");
            let expected = if level == NotificationLevel::Error {
                (String::new(), failure)
            } else {
                (failure, String::new())
            };
            for _ in 0..2 {
                assert_eq!(draw(&mut state), expected);
            }
        }

        let mut state = refreshing;
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: Some(provider_id),
            provider: ProviderKind::Ollama,
            models: Vec::new(),
        });
        let spoken = draw(&mut state).0;
        assert!(spoken.starts_with("Models refreshed: "), "{spoken}");
        assert!(!spoken.contains("Querying"), "{spoken}");
    }

    #[test]
    fn screen_reader_started_later_does_not_read_old_messages() {
        let mut state = ShaleUiState::default();
        let start = Instant::now();
        state.announce("Copied");
        assert_eq!(draw(&mut state).0, "Copied");
        state.push_notification(NotificationLevel::Error, "Export failed", "Disk full");
        state.push_notification(NotificationLevel::Warning, "Budget", "80% used");
        assert!(!state.speak_announcements(false, start));
        assert_eq!(
            state.polite_announcements.region_text(),
            "",
            "a region must not keep text for a screen reader to find"
        );

        let mut just_started = state.clone();
        assert_eq!(draw(&mut just_started).1, "Export failed: Disk full");
        assert_eq!(draw(&mut just_started).0, "Budget: 80% used");

        let later = Instant::now() + MAX_ANNOUNCEMENT_WAIT * 2;
        assert!(!state.speak_announcements(true, later));
        assert_eq!(state.assertive_announcements.region_text(), "");
        assert_eq!(state.polite_announcements.region_text(), "");
    }

    #[test]
    fn errors_that_were_never_on_screen_wait_for_a_screen_reader() {
        // The toast stack holds three, so the first of these is never drawn.
        let mut state = ShaleUiState::default();
        for ix in 0..4 {
            state.push_notification(NotificationLevel::Error, "Export failed", format!("#{ix}"));
        }
        state.speak_announcements(false, Instant::now());
        let later = Instant::now() + MAX_ANNOUNCEMENT_WAIT * 2;
        state.speak_announcements(true, later);
        assert_eq!(
            state.assertive_announcements.region_text(),
            "Export failed: #0"
        );

        // The Quick Ask window draws no toasts at all.
        let mut state = ShaleUiState::default();
        state.standalone_quick_ask = true;
        state.push_notification(NotificationLevel::Error, "Database", "Needs attention");
        state.speak_announcements(false, Instant::now());
        state.speak_announcements(true, later);
        assert_eq!(
            state.assertive_announcements.region_text(),
            "Database: Needs attention"
        );
    }

    #[test]
    fn running_screen_reader_still_hears_what_happened_while_the_window_was_covered() {
        let mut state = ShaleUiState::default();
        draw(&mut state);
        state.announce("Response complete");
        state.speak_announcements(true, Instant::now() + MAX_ANNOUNCEMENT_WAIT * 2);
        assert_eq!(
            state.polite_announcements.region_text(),
            "Response complete"
        );
    }

    #[test]
    fn arena_that_ends_before_the_next_frame_announces_only_the_result() {
        let columns = (0..2)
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
            window_id: state.window_id,
            session: Box::new(session),
        });
        for column_index in 0..2 {
            let _ = state.apply_core_event(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                pricing: None,
                status: MessageStatus::Error("Connection refused".into()),
                error_kind: None,
            });
        }
        assert_eq!(
            draw(&mut state).0,
            "Arena: 0 of 2 columns finished, 2 failed"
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
            window_id: state.window_id,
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
                pricing: None,
                status,
                error_kind: None,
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
        assert!(
            state.speak_announcements(true, Instant::now()),
            "another frame is needed"
        );
        assert_eq!(state.assertive_announcements.region_text(), "Disk full");
        assert_eq!(state.polite_announcements.region_text(), "");
        assert!(!state.speak_announcements(true, Instant::now()));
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
        state.push_polite(AnnouncementKind::Counter, "Match 1 of 2".into(), None);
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

    #[test]
    fn arena_blind_toggle_and_reveal_announce_and_deduplicate() {
        let mut state = ShaleUiState::default();
        state.toggle_arena_blind_mode();
        assert_eq!(
            draw(&mut state),
            ("Blind mode on".to_owned(), String::new())
        );

        let cols = vec![
            ArenaColumn::new(ProviderKind::Anthropic, "claude-a", ModelParams::default()),
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-b", ModelParams::default()),
        ];
        let session = ArenaSession::new("Blind prompt", cols).expect("valid session");
        let session_id = session.id;
        let _ = state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(session),
        });
        draw(&mut state);

        state.reveal_arena_blind_models();
        assert_eq!(
            draw(&mut state),
            ("Model identities revealed".to_owned(), String::new())
        );

        // Repeated reveal while already revealed emits nothing.
        state.reveal_arena_blind_models();
        assert!(
            !state.polite_announcements.speak(),
            "already-revealed blind session must not re-announce"
        );

        state.toggle_arena_blind_mode();
        assert_eq!(
            draw(&mut state),
            ("Blind mode off".to_owned(), String::new())
        );

        // Re-enabling blind mode and picking a winner via CoreEvent announces reveal once.
        state.toggle_arena_blind_mode();
        assert_eq!(draw(&mut state).0, "Blind mode on");
        let _ = state.apply_core_event(CoreEvent::ArenaWinnerPicked {
            session_id,
            column_index: 0,
            blind: true,
        });
        assert_eq!(draw(&mut state).0, "Model identities revealed");
        let _ = state.apply_core_event(CoreEvent::ArenaWinnerPicked {
            session_id,
            column_index: 0,
            blind: true,
        });
        assert!(!state.polite_announcements.speak());
    }

    #[test]
    fn sidebar_bulk_selection_coalesces_counts_and_clears() {
        let now = Utc::now();
        let make_conv = |title: &str| shale_core::ConversationSummary {
            id: ConversationId::new(),
            title: title.into(),
            folder_id: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now,
            updated_at: now,
            message_count: 1,
            preview: None,
        };
        let c1 = make_conv("First");
        let c2 = make_conv("Second");
        let c3 = make_conv("Third");
        let mut state = ShaleUiState::default();
        state.conversations = vec![c1.clone(), c2.clone(), c3.clone()];

        // Rapid selection updates in one frame coalesce to only the latest count.
        state.toggle_select_conversation(c1.id);
        state.select_conversation_range(c3.id);
        assert_eq!(
            draw(&mut state),
            ("3 chats selected".to_owned(), String::new())
        );

        state.toggle_select_conversation(c2.id);
        assert_eq!(draw(&mut state).0, "2 chats selected");

        state.select_all_visible_conversations();
        assert_eq!(draw(&mut state).0, "3 chats selected");
        state.select_all_visible_conversations();
        assert!(
            !state.polite_announcements.speak(),
            "no-op select all must not spam"
        );

        state.clear_conversation_selection();
        assert_eq!(draw(&mut state).0, "Selection cleared");
        state.clear_conversation_selection();
        assert!(
            !state.polite_announcements.speak(),
            "clearing empty selection must not announce"
        );

        // Deselecting the last chat clears selection.
        state.toggle_select_conversation(c1.id);
        assert_eq!(draw(&mut state).0, "1 chat selected");
        state.toggle_select_conversation(c1.id);
        assert_eq!(draw(&mut state).0, "Selection cleared");

        // Quiet clear suppresses "Selection cleared" when a bulk action announces its own outcome.
        state.toggle_select_conversation(c1.id);
        draw(&mut state);
        state.clear_conversation_selection_quiet();
        state.announce_chats_archived(1, true);
        assert_eq!(draw(&mut state).0, "Archived 1 chat");
        state.announce_chats_archived(3, false);
        assert_eq!(draw(&mut state).0, "Unarchived 3 chats");
    }

    #[test]
    fn inspector_request_snapshot_loading_drops_if_resolved_before_frame() {
        let conversation = Conversation::new("Inspector");
        let conversation_id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let m1 = Message::assistant(
            conversation_id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            "hello",
            MessageStatus::Complete,
        );
        let m1_id = m1.id;
        let m2 = Message::assistant(
            conversation_id,
            Some(m1_id),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "world",
            MessageStatus::Complete,
        );
        let m2_id = m2.id;
        let _ = tree.insert_message(m1);
        let _ = tree.insert_message(m2);

        let mut state = ShaleUiState::default();
        state.active_tree = Some(tree);
        state.inspector_collapsed = false;
        state.inspector_tab = InspectorTab::Request;
        state.inspected_message_id = Some(m1_id);
        state.inspected_request_seq = 1;
        state.inspected_request_state = InspectedRequestState::Loading {
            message_id: m1_id,
            request_seq: 1,
        };
        state.announce_inspector_request_loading(m1_id, 1);
        assert_eq!(draw(&mut state).0, "Loading request snapshot…");

        // Resolving before the next frame drops the waiting "Loading..." start announcement.
        state.inspected_request_seq = 2;
        state.inspected_request_state = InspectedRequestState::Loading {
            message_id: m1_id,
            request_seq: 2,
        };
        state.announce_inspector_request_loading(m1_id, 2);
        let snapshot = shale_core::MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-4.1".into(),
            params: ModelParams::default(),
            system_prompt: None,
            native_web_search: false,
            supports_vision: false,
            image_output: None,
            discovered_max_output_tokens: None,
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: Vec::new(),
            omitted_rounds: 0,
            truncated: false,
        };
        let _ = state.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: state.window_id,
            request_seq: 2,
            conversation_id,
            message_id: m1_id,
            snapshot: Some(Box::new(snapshot.clone())),
        });
        assert_eq!(draw(&mut state).0, "Request snapshot loaded");

        // Duplicate delivery for the same already-loaded message does not re-announce.
        let _ = state.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: state.window_id,
            request_seq: 2,
            conversation_id,
            message_id: m1_id,
            snapshot: Some(Box::new(snapshot)),
        });
        assert!(!state.polite_announcements.speak());

        // Switching to m2 with None snapshot announces unavailability; stale seq is ignored.
        state.inspected_message_id = Some(m2_id);
        state.inspected_request_seq = 3;
        state.inspected_request_state = InspectedRequestState::Loading {
            message_id: m2_id,
            request_seq: 3,
        };
        let _ = state.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: state.window_id,
            request_seq: 2,
            conversation_id,
            message_id: m2_id,
            snapshot: None,
        });
        assert!(!state.polite_announcements.speak());

        let _ = state.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: state.window_id,
            request_seq: 3,
            conversation_id,
            message_id: m2_id,
            snapshot: None,
        });
        assert_eq!(draw(&mut state).0, "No request snapshot recorded");
    }

    #[test]
    fn inspector_request_snapshot_announcements_gate_on_visible_request_tab() {
        let conversation = Conversation::new("Inspector visibility");
        let conversation_id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let m1 = Message::assistant(
            conversation_id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            "first",
            MessageStatus::Complete,
        );
        let m1_id = m1.id;
        let m2 = Message::assistant(
            conversation_id,
            Some(m1_id),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "second",
            MessageStatus::Complete,
        );
        let m2_id = m2.id;
        let _ = tree.insert_message(m1);
        let _ = tree.insert_message(m2);

        let sample_snapshot = || shale_core::MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-4.1".into(),
            params: ModelParams::default(),
            system_prompt: None,
            native_web_search: false,
            supports_vision: false,
            image_output: None,
            discovered_max_output_tokens: None,
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: Vec::new(),
            omitted_rounds: 0,
            truncated: false,
        };

        let make_loading_state = |seq: u64| {
            let mut state = ShaleUiState::default();
            state.active_tree = Some(tree.clone());
            state.mode = AppMode::Chat;
            state.inspector_collapsed = false;
            state.inspector_tab = InspectorTab::Request;
            state.inspected_message_id = Some(m1_id);
            state.inspected_request_seq = seq;
            state.inspected_request_state = InspectedRequestState::Loading {
                message_id: m1_id,
                request_seq: seq,
            };
            state.announce_inspector_request_loading(m1_id, seq);
            state
        };

        // 1. Switching Inspector tab cancels pending loading and suppresses arrival.
        let mut switched_tab = make_loading_state(1);
        switched_tab.inspector_tab = InspectorTab::Overview;
        assert_eq!(draw(&mut switched_tab).0, "");
        let _ = switched_tab.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: switched_tab.window_id,
            request_seq: 1,
            conversation_id,
            message_id: m1_id,
            snapshot: Some(Box::new(sample_snapshot())),
        });
        assert_eq!(draw(&mut switched_tab).0, "");

        // 2. Switching inspected message cancels pending loading and ignores stale arrival.
        let mut switched_msg = make_loading_state(2);
        switched_msg.inspected_message_id = Some(m2_id);
        assert_eq!(draw(&mut switched_msg).0, "");
        let _ = switched_msg.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: switched_msg.window_id,
            request_seq: 2,
            conversation_id,
            message_id: m1_id,
            snapshot: Some(Box::new(sample_snapshot())),
        });
        assert_eq!(draw(&mut switched_msg).0, "");

        // 3. Collapsing Inspector cancels pending loading and suppresses arrival.
        let mut collapsed = make_loading_state(3);
        collapsed.inspector_collapsed = true;
        assert_eq!(draw(&mut collapsed).0, "");
        let _ = collapsed.apply_core_event(CoreEvent::MessageRequestLoaded {
            window_id: collapsed.window_id,
            request_seq: 3,
            conversation_id,
            message_id: m1_id,
            snapshot: Some(Box::new(sample_snapshot())),
        });
        assert_eq!(draw(&mut collapsed).0, "");

        // 4. Leaving Chat mode (Settings or Arena) cancels pending loading and suppresses arrival.
        for other_mode in [AppMode::Settings, AppMode::Arena] {
            let mut left_chat = make_loading_state(4);
            left_chat.mode = other_mode;
            assert_eq!(draw(&mut left_chat).0, "");
            let _ = left_chat.apply_core_event(CoreEvent::MessageRequestLoaded {
                window_id: left_chat.window_id,
                request_seq: 4,
                conversation_id,
                message_id: m1_id,
                snapshot: None,
            });
            assert_eq!(draw(&mut left_chat).0, "");
        }
    }

    #[test]
    fn keybinding_conflicts_are_assertive_deduplicated_and_localized() {
        let mut state = ShaleUiState::default();
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Keybindings;
        let _ = state.apply_core_event(CoreEvent::GlobalHotkeyStatusUpdated {
            status: shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: "X11".into(),
                shortcut: "Alt+Space".into(),
                portal_trigger_description: None,
                diagnostic: Some("Already grabbed by another app".into()),
                fallback_instructions: None,
            },
        });
        assert_eq!(
            draw(&mut state),
            (
                String::new(),
                "Global shortcut conflict: Already grabbed by another app".to_owned(),
            )
        );

        // Identical error status does not re-queue an assertive announcement.
        let _ = state.apply_core_event(CoreEvent::GlobalHotkeyStatusUpdated {
            status: shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: "X11".into(),
                shortcut: "Alt+Space".into(),
                portal_trigger_description: None,
                diagnostic: Some("Already grabbed by another app".into()),
                fallback_instructions: None,
            },
        });
        assert!(!state.assertive_announcements.speak());

        // Leaving Keybindings clears transient validation errors while preserving live OS errors.
        state.global_shortcut_conflict = Some("Transient validation conflict".into());
        state.clear_transient_keybinding_state();
        assert_eq!(
            state.global_shortcut_conflict.as_deref(),
            Some("Already grabbed by another app")
        );
        state.announce_visible_global_shortcut_conflict();
        assert_eq!(
            draw(&mut state).1.trim_end_matches('\u{a0}'),
            "Global shortcut conflict: Already grabbed by another app"
        );

        let mut transient_only = ShaleUiState::default();
        transient_only.global_quick_ask_shortcut = "CmdOrCtrl+Shift+N".into();
        transient_only.global_shortcut_conflict = Some("Transient conflict".into());
        transient_only.in_app_shortcut_conflict = Some("Transient in-app conflict".into());
        transient_only.clear_transient_keybinding_state();
        assert!(transient_only.global_shortcut_conflict.is_none());
        assert!(transient_only.in_app_shortcut_conflict.is_none());
        transient_only.announce_visible_global_shortcut_conflict();
        let spoken = draw(&mut transient_only).1;
        assert!(
            spoken.starts_with("Global shortcut conflict:") && spoken.contains("New Window"),
            "expected saved shortcut problem to announce after transient error cleared: {spoken}"
        );

        // Visible conflict banners count as seen on screen when no screen reader is running.
        let mut unheard = ShaleUiState::default();
        unheard.mode = AppMode::Settings;
        unheard.settings_tab = SettingsTab::Keybindings;
        unheard.in_app_shortcut_conflict = Some("Ctrl+K is already used".into());
        unheard.announce_in_app_shortcut_conflict("Ctrl+K is already used");
        unheard.speak_announcements(false, Instant::now());
        unheard.speak_announcements(true, Instant::now() + MAX_ANNOUNCEMENT_WAIT * 2);
        assert_eq!(unheard.assertive_announcements.region_text(), "");

        // Non-English catalogs produce localized announcements.
        let mut german = ShaleUiState::default();
        german.language = shale_core::UiLocale::De;
        german.toggle_arena_blind_mode();
        assert_eq!(draw(&mut german).0, "Blindmodus ein");

        let mut japanese = ShaleUiState::default();
        japanese.language = shale_core::UiLocale::Ja;
        japanese.announce_chats_archived(2, true);
        assert_eq!(draw(&mut japanese).0, "2 件のチャットをアーカイブしました");
    }

    #[test]
    fn sidebar_bulk_pin_and_folder_move_announcements_are_localized() {
        let mut en = ShaleUiState::default();
        en.announce_chats_pinned(1, true);
        assert_eq!(draw(&mut en).0, "Pinned 1 chat");
        en.announce_chats_pinned(2, false);
        assert_eq!(draw(&mut en).0, "Unpinned 2 chats");
        en.announce_chats_moved_to_folder(1, "Work");
        assert_eq!(draw(&mut en).0, "Moved 1 chat to Work");
        en.announce_chats_moved_to_folder(3, "Work");
        assert_eq!(draw(&mut en).0, "Moved 3 chats to Work");
        en.announce_chats_unfiled(1);
        assert_eq!(draw(&mut en).0, "Removed 1 chat from folder");
        en.announce_chats_unfiled(2);
        assert_eq!(draw(&mut en).0, "Removed 2 chats from folder");

        let mut de = ShaleUiState::default();
        de.language = shale_core::UiLocale::De;
        de.announce_chats_pinned(2, true);
        assert_eq!(draw(&mut de).0, "2 Chats angeheftet");
        de.announce_chats_moved_to_folder(1, "Arbeit");
        assert_eq!(draw(&mut de).0, "1 Chat in Ordner Arbeit verschoben");

        let mut es = ShaleUiState::default();
        es.language = shale_core::UiLocale::Es;
        es.announce_chats_unfiled(2);
        assert_eq!(draw(&mut es).0, "2 chats quitados de la carpeta");

        let mut ja = ShaleUiState::default();
        ja.language = shale_core::UiLocale::Ja;
        ja.announce_chats_pinned(2, false);
        assert_eq!(draw(&mut ja).0, "2 件のチャットのピン留めを外しました");

        let mut zh = ShaleUiState::default();
        zh.language = shale_core::UiLocale::ZhCn;
        zh.announce_chats_moved_to_folder(2, "工作");
        assert_eq!(draw(&mut zh).0, "已将 2 个对话移至文件夹 工作");
    }
}
