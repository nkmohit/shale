//! Notifications: durations, progress, coalescing and routing to windows.

use crate::activity::ActivitySource;
use crate::status::AnnouncedAction;
use shale_core::{
    AppCommand, ConversationId, HtmlExportReport, MessageId, Notice, NoticeScope,
    NotificationLevel, ProviderId, ProviderKind,
};

use super::ShaleUiState;
use super::models::format_model_count;

/// Default auto-dismiss duration for `Info` and `Success` toasts (4 seconds).
pub const TOAST_INFO_DURATION_MS: u64 = 4_000;
/// Default auto-dismiss duration for `Warning` toasts (8 seconds).
pub const TOAST_WARNING_DURATION_MS: u64 = 8_000;
/// Default auto-dismiss duration for `Error` toasts (15 seconds).
pub const TOAST_ERROR_DURATION_MS: u64 = 15_000;
/// Fallback timeout for in-progress keyed toasts (e.g. model refresh) if no resolution arrives.
pub const TOAST_PROGRESS_DURATION_MS: u64 = 15_000;

/// Toast key prefix of startup notices whose dismissal is recorded.
const ACKNOWLEDGED_NOTICE_KEY_PREFIX: &str = "acknowledged-startup-notice:";
/// Key prefix of startup notices that need no acknowledgement.
const STARTUP_NOTICE_KEY_PREFIX: &str = "startup-notice:";

/// Correlation key of the sticky notice that knowledge excerpts leave this device.
pub(super) const KNOWLEDGE_DISCLOSURE_TOAST_KEY: &str = "knowledge-disclosure";

/// Correlation key of the sticky error shown when another build migrated the database schema.
pub(super) const SCHEMA_UPDATED_TOAST_KEY: &str = "schema-updated-restart-required";

/// Returns the default auto-dismiss duration in milliseconds for a notification level.
#[must_use]
pub const fn default_toast_duration_ms(level: NotificationLevel) -> u64 {
    match level {
        NotificationLevel::Info | NotificationLevel::Success => TOAST_INFO_DURATION_MS,
        NotificationLevel::Warning => TOAST_WARNING_DURATION_MS,
        NotificationLevel::Error => TOAST_ERROR_DURATION_MS,
    }
}

/// Correlation key of the toast that shows how far a chat import is.
pub(super) const IMPORT_PROGRESS_TOAST_KEY: &str = "import-progress";

/// Whether the engine sent this notification while an import is running.
pub(super) fn is_import_progress_title(title: &str) -> bool {
    title.starts_with("Importing ") && title.ends_with(" Export")
}

/// Whether the engine sent this notification at the end of a chat import.
pub(super) fn is_import_result_title(title: &str) -> bool {
    matches!(
        title.strip_prefix("ChatGPT ").unwrap_or(title),
        "Import Complete" | "Import Cancelled" | "Import Failed"
    )
}

/// Transient toast notification displayed in the floating notification stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    pub id: u64,
    /// Optional correlation key for progress toasts that resolve/replace in place.
    pub key: Option<String>,
    pub level: NotificationLevel,
    pub title: String,
    pub message: String,
    /// Number of coalesced identical occurrences (`1` for a single toast).
    pub count: usize,
    /// Remaining auto-dismiss time in milliseconds (`None` = sticky until dismissed).
    pub remaining_ms: Option<u64>,
    /// Whether the auto-dismiss timer is currently paused (e.g. while hovered).
    pub paused: bool,
    /// What the toast is about, if it has a button that leads there.
    pub opens: Option<ActivitySource>,
}

impl ToastMessage {
    fn is_startup_notice(&self) -> bool {
        self.key.as_deref().is_some_and(|key| {
            key.starts_with(ACKNOWLEDGED_NOTICE_KEY_PREFIX)
                || key.starts_with(STARTUP_NOTICE_KEY_PREFIX)
        })
    }
}

impl ShaleUiState {
    /// Returns the deterministic correlation key for a provider's model-refresh progress toast.
    #[must_use]
    pub fn refresh_models_toast_key(provider_id: ProviderId) -> String {
        format!("refresh-models:{provider_id}")
    }

    /// Records how "Copy plain" ended. Only a reply that was really converted is marked as
    /// copied. Otherwise its Markdown is on the clipboard, and a notification says so.
    pub fn set_plain_copy_result(&mut self, message_id: MessageId, converted: bool) {
        self.copied_message_id = None;
        self.copied_plain_message_id = converted.then_some(message_id);
        if !converted {
            self.push_notification(
                NotificationLevel::Warning,
                "Copied as Markdown",
                "This reply could not be converted to plain text, so it was copied with its Markdown formatting.",
            );
        }
    }

    /// Keeps the saved file of the last export when the same export is only counted again, and
    /// ignores a count that the user has made obsolete by choosing something else. Counts run at
    /// the same time, so an older one can end last.
    pub(super) fn apply_html_export_report(&mut self, mut report: HtmlExportReport) {
        let is_current = report.options == self.html_export_options
            && Some(report.conversation_id) == self.active_conversation_id();
        if report.saved_path.is_none() && !is_current {
            return;
        }
        if report.saved_path.is_none()
            && let Some(last) = &self.last_html_export
            && last.conversation_id == report.conversation_id
            && last.options == report.options
        {
            report.saved_path.clone_from(&last.saved_path);
        }
        self.last_html_export = Some(report);
    }

    /// Appends a transient notification toast, coalescing identical active toasts with a count
    /// badge and capping the visible stack to 3 items.
    pub fn push_notification(
        &mut self,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        let title = title.into();
        let message = message.into();
        let duration = self.toast_duration_ms(level);
        self.record_notification(level, &title, &message);
        if let Some(idx) = self.notifications.iter().position(|t| {
            t.key.is_none() && t.level == level && t.title == title && t.message == message
        }) {
            let mut existing = self.notifications.remove(idx);
            existing.count = existing.count.saturating_add(1);
            existing.remaining_ms = duration;
            existing.paused = false;
            self.notifications.push(existing);
            return;
        }
        self.make_room_for_notification();
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.notifications.push(ToastMessage {
            id,
            key: None,
            level,
            title,
            message,
            count: 1,
            remaining_ms: duration,
            paused: false,
            opens: None,
        });
    }

    /// Auto-dismiss duration for a new toast under the user's notification duration preference.
    fn toast_duration_ms(&self, level: NotificationLevel) -> Option<u64> {
        self.notification_duration
            .apply(default_toast_duration_ms(level))
    }

    /// Shows the running totals of an import in one toast that is updated in place.
    ///
    /// Progress is less important than anything else on screen, so it never pushes out a
    /// warning or an error: when only those are visible, it is not shown.
    pub(super) fn show_import_progress(&mut self, title: String, message: String) {
        if let Some(toast) = self
            .notifications
            .iter_mut()
            .find(|t| t.key.as_deref() == Some(IMPORT_PROGRESS_TOAST_KEY))
        {
            toast.title = title;
            toast.message = message;
            toast.remaining_ms = self.notification_duration.apply(TOAST_PROGRESS_DURATION_MS);
            return;
        }
        if self.notifications.len() >= 3 {
            let Some(replaceable) = self.notifications.iter().position(|t| {
                t.key.is_none()
                    && matches!(
                        t.level,
                        NotificationLevel::Info | NotificationLevel::Success
                    )
            }) else {
                return;
            };
            self.notifications.remove(replaceable);
        }
        self.upsert_keyed_notification(
            IMPORT_PROGRESS_TOAST_KEY,
            NotificationLevel::Info,
            title,
            message,
            Some(TOAST_PROGRESS_DURATION_MS),
        );
    }

    /// Drops the oldest toasts above the stack limit. Startup notices and the knowledge notice
    /// stay, because only the user may dismiss them. Other toasts without a timer remain in the
    /// notification log.
    fn make_room_for_notification(&mut self) {
        while self.notifications.len() >= 3
            && let Some(oldest) = self.notifications.iter().position(|toast| {
                !toast.is_startup_notice()
                    && !matches!(
                        toast.key.as_deref(),
                        Some(KNOWLEDGE_DISCLOSURE_TOAST_KEY | SCHEMA_UPDATED_TOAST_KEY)
                    )
            })
        {
            self.notifications.remove(oldest);
        }
    }

    /// Shows a startup notice that stays until the user dismisses it.
    ///
    /// With an `acknowledge_id`, dismissing it also yields a command that records
    /// the notice as dealt with (see [`Self::dismiss_notification`]).
    pub fn push_startup_notice(
        &mut self,
        acknowledge_id: Option<&str>,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        let title = title.into();
        let key = match acknowledge_id {
            Some(id) => format!("{ACKNOWLEDGED_NOTICE_KEY_PREFIX}{id}"),
            None => format!("{STARTUP_NOTICE_KEY_PREFIX}{title}"),
        };
        self.upsert_keyed_notification(key, level, title, message, None);
    }

    /// Inserts or replaces a keyed progress notification toast in place.
    ///
    /// Progress is announced but not logged: only the outcome that resolves it is worth keeping.
    pub fn upsert_keyed_notification(
        &mut self,
        key: impl Into<String>,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
        duration_ms: Option<u64>,
    ) {
        let key = key.into();
        let title = title.into();
        let message = message.into();
        // A notice without a duration is not progress: no outcome will be logged for it later.
        let is_progress = duration_ms.is_some();
        let duration_ms = duration_ms.and_then(|ms| self.notification_duration.apply(ms));
        if !is_progress {
            self.record_notification(level, &title, &message);
        } else if !self.toasts_announced_elsewhere {
            self.announce_start(
                AnnouncedAction::Progress(key.clone()),
                format!("{title}: {message}"),
            );
        }
        if let Some(idx) = self
            .notifications
            .iter()
            .position(|t| t.key.as_deref() == Some(key.as_str()))
        {
            let mut existing = self.notifications.remove(idx);
            existing.level = level;
            existing.title = title;
            existing.message = message;
            existing.count = 1;
            existing.remaining_ms = duration_ms;
            existing.paused = false;
            self.notifications.push(existing);
            return;
        }
        self.make_room_for_notification();
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.notifications.push(ToastMessage {
            id,
            key: Some(key),
            level,
            title,
            message,
            count: 1,
            remaining_ms: duration_ms,
            paused: false,
            opens: None,
        });
    }

    /// Replaces an active keyed progress toast with its final resolved notification.
    ///
    /// Returns `true` if a matching keyed toast was found and updated.
    pub fn resolve_keyed_notification(
        &mut self,
        key: &str,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) -> bool {
        let Some(idx) = self
            .notifications
            .iter()
            .position(|t| t.key.as_deref() == Some(key))
        else {
            return false;
        };
        let duration = self.toast_duration_ms(level);
        let title = title.into();
        let message = message.into();
        let mut resolved = self.notifications.remove(idx);
        // After the progress toast is gone, so that its waiting announcement is dropped.
        self.record_notification(level, &title, &message);
        resolved.key = None;
        resolved.level = level;
        resolved.title = title;
        resolved.message = message;
        resolved.count = 1;
        resolved.remaining_ms = duration;
        resolved.paused = false;
        self.notifications.push(resolved);
        true
    }

    pub(super) fn resolve_refresh_models_toast_on_update(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_count: usize,
    ) {
        let matched = if let Some(pid) = provider_id {
            let key = Self::refresh_models_toast_key(pid);
            let exists = self
                .notifications
                .iter()
                .any(|t| t.key.as_deref() == Some(key.as_str()));
            exists.then(|| {
                let name = self
                    .providers
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.display_name.clone())
                    .unwrap_or_else(|| provider.display_name().to_owned());
                (key, name)
            })
        } else {
            self.providers.iter().find_map(|p| {
                if p.kind != provider {
                    return None;
                }
                let key = Self::refresh_models_toast_key(p.id);
                self.notifications
                    .iter()
                    .any(|t| t.key.as_deref() == Some(key.as_str()))
                    .then(|| (key, p.display_name.clone()))
            })
        };

        if let Some((key, provider_name)) = matched {
            // Only the window that asked for the refresh shows this toast, so no other window can
            // announce it.
            self.toasts_announced_elsewhere = false;
            self.resolve_keyed_notification(
                &key,
                NotificationLevel::Success,
                "Models refreshed",
                format!("{provider_name} · {}", format_model_count(model_count)),
            );
        }
    }

    fn find_refresh_models_toast_key_by_name(&self, provider_name: &str) -> Option<String> {
        let needle = format!("Querying {provider_name} catalog");
        if let Some(key) = self.notifications.iter().find_map(|t| {
            let k = t.key.as_deref()?;
            (k.starts_with("refresh-models:") && t.message == needle).then(|| k.to_owned())
        }) {
            return Some(key);
        }
        self.providers.iter().find_map(|p| {
            if p.display_name != provider_name && p.kind.display_name() != provider_name {
                return None;
            }
            let key = Self::refresh_models_toast_key(p.id);
            self.notifications
                .iter()
                .any(|t| t.key.as_deref() == Some(key.as_str()))
                .then_some(key)
        })
    }

    /// Whether a routed notice belongs in this window: it is about the open conversation, or
    /// answers something this window asked for or still shows as in progress.
    #[must_use]
    pub fn notice_belongs_here(&self, notice: &Notice) -> bool {
        match notice.scope {
            NoticeScope::App => self.refresh_models_toast_key_for(&notice.title).is_some(),
            NoticeScope::Window(window_id) => window_id == self.window_id,
            NoticeScope::Conversation(id) => self.active_conversation_id() == Some(id),
        }
    }

    /// Whether this window is currently displaying `id` in Chat mode (where inline
    /// stream-error banners are visible). Returns `false` in Arena, Settings, or standalone
    /// Quick Ask even when `id` remains the active conversation.
    #[must_use]
    pub fn is_conversation_visible(&self, id: ConversationId) -> bool {
        self.shown_source() == Some(ActivitySource::Conversation(id))
    }

    pub(super) fn refresh_models_toast_key_for(&self, title: &str) -> Option<String> {
        let provider_name = title
            .strip_suffix(" Model Refresh Failed")
            .or_else(|| title.strip_suffix(" Configuration Error"))?;
        self.find_refresh_models_toast_key_by_name(provider_name)
    }

    /// Sets whether a toast's auto-dismiss timer is paused (e.g. while hovered).
    /// Returns `true` if the pause state changed.
    pub fn set_notification_paused(&mut self, id: u64, paused: bool) -> bool {
        if let Some(toast) = self.notifications.iter_mut().find(|t| t.id == id)
            && toast.paused != paused
        {
            toast.paused = paused;
            return true;
        }
        false
    }

    /// Returns `true` if any active toast has a finite auto-dismiss countdown.
    #[must_use]
    pub fn has_expiring_notifications(&self) -> bool {
        self.notifications.iter().any(|t| t.remaining_ms.is_some())
    }

    /// Advances active (non-paused) toast timers by `elapsed_ms` and removes expired toasts.
    /// Returns `true` if at least one toast was dismissed.
    pub fn advance_notification_timers(&mut self, elapsed_ms: u64) -> bool {
        let before = self.notifications.len();
        for toast in &mut self.notifications {
            if !toast.paused
                && let Some(rem) = &mut toast.remaining_ms
            {
                *rem = rem.saturating_sub(elapsed_ms);
            }
        }
        self.notifications.retain(|t| t.remaining_ms != Some(0));
        self.notifications.len() != before
    }

    /// Dismisses a single toast notification by its monotonic identifier.
    ///
    /// Returns the command that records the dismissal, if the notice asks for one.
    #[must_use]
    pub fn dismiss_notification(&mut self, id: u64) -> Option<AppCommand> {
        let index = self.notifications.iter().position(|t| t.id == id)?;
        let key = self.notifications.remove(index).key?;
        if key == KNOWLEDGE_DISCLOSURE_TOAST_KEY {
            return Some(AppCommand::AcknowledgeKnowledgeDisclosure);
        }
        let id = key.strip_prefix(ACKNOWLEDGED_NOTICE_KEY_PREFIX)?.to_owned();
        Some(AppCommand::AcknowledgeStartupNotice { id })
    }
}
