//! Binds a window to its chat, starts new chats and keeps messages that were not sent.

use std::time::Duration;

use gpui_kit::{App, Context, Window};
use shale_core::{AppCommand, FolderId, NotificationLevel, ProviderChoiceError, ProviderId};

use crate::state::{AppMode, ModelSelection};

use super::ShaleRootView;

impl ShaleRootView {
    /// Records the active preset, model, and parameters on the open conversation.
    pub(crate) fn bind_active_conversation(&mut self) {
        if let Some(command) = self.state.bind_active_conversation() {
            self.emit_command(command);
        }
    }

    /// Records the selection on the open conversation only if the user changed it.
    pub(super) fn bind_edited_conversation(&mut self) {
        if let Some(command) = self.state.bind_edited_conversation() {
            self.emit_command(command);
        }
    }

    /// Records a sampling parameter change on the open conversation and the defaults.
    pub(crate) fn commit_sampling_choice(&mut self) {
        self.state.commit_sampling_choice();
        self.bind_active_conversation();
    }

    pub(super) fn rebind_after_one_off_turn(&mut self) {
        if let Some(command) = self.state.rebind_after_one_off_turn() {
            self.emit_command(command);
        }
    }

    /// Returns the card for a new turn with `model` and saves an unsaved system prompt edit on
    /// the chat.
    ///
    /// If the card is unclear or gone, asks the user to choose. The caller must then send
    /// nothing. The turn never goes to another card.
    pub(crate) fn begin_turn(
        &mut self,
        model: &ModelSelection,
        cx: &mut Context<Self>,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        let provider_id = self.request_provider_for(model, cx)?;
        // The engine records the turn's model and parameters with the message itself.
        if let Some(command) = self.state.bind_conversation_for_turn() {
            self.emit_command(command);
        }
        Ok(provider_id)
    }

    /// Redraws the sidebar for the current local day and waits for the next one.
    ///
    /// The redraw also renews the age labels, and regroups the list only if the day or the time
    /// zone changed.
    pub(super) fn refresh_sidebar_day(&mut self, cx: &mut Context<Self>) {
        self.schedule_sidebar_day_refresh(cx);
        cx.notify();
    }

    /// Starts the single timer that fires when the next local day begins, replacing any earlier
    /// one. Nothing wakes the app in between.
    pub(super) fn schedule_sidebar_day_refresh(&mut self, cx: &mut Context<Self>) {
        // Aim just past midnight, so that a timer that runs slightly fast does not fire on the
        // old day.
        const PAST_MIDNIGHT: Duration = Duration::from_secs(1);
        let now = chrono::Utc::now();
        let delay = (self.state.next_sidebar_day_start(now) - now)
            .to_std()
            .unwrap_or_default()
            + PAST_MIDNIGHT;
        self.sidebar_day_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |view, cx| view.refresh_sidebar_day(cx));
        }));
    }

    pub(crate) fn create_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_new_chat_in(None, window, cx);
    }

    /// Starts a chat in `folder_id`, where the folder's preset applies if it has one.
    pub(crate) fn create_new_chat_in(
        &mut self,
        folder_id: Option<FolderId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_quick_ask_state(cx);
        self.discard_dictation_when_leaving_chat(None);
        self.show_blank_chat(window, cx);
        // First messages already queued in `pending_sends` keep waiting for their own creates.
        let request_id = self.state.begin_create_conversation();
        self.state.folder_ui.new_chat_folder = folder_id;
        let preset_id = self.state.preset_for_new_chat(folder_id);
        self.emit_navigation(AppCommand::CreateConversation {
            title: None,
            folder_id,
            preset_id,
            request_id: Some(request_id),
        });
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Switches the window to an empty chat with no conversation behind it yet.
    fn show_blank_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.mode = AppMode::Chat;
        self.bind_edited_conversation();
        self.state.active_tree = None;
        self.state.clear_inspected_message_state();
        // New chats start from the workspace default, not from the chat being left.
        self.state.restore_workspace_selection();
        self.sync_model_param_widgets(window, cx);
        self.state.invalidate_active_path_cache();
        self.cancel_edit_and_branch(window, cx);
        self.leave_chat_draft(window, cx);
        self.state.highlighted_message_id = None;
        self.state.draft_knowledge_overrides.clear();
        self.streaming_text_view = None;
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
    }

    /// Whether the composer holds nothing the user could lose: no text, attachments,
    /// half-filled prompt template, or message edit (which has the unsent draft set aside).
    pub(super) fn composer_is_empty(&self, cx: &App) -> bool {
        self.active_prompt_vars.is_none()
            && self.state.editing_message_id.is_none()
            && self.state.composer_attachments.is_empty()
            && self.state.pending_url_fetches.is_empty()
            && self.state.pending_image_conversions.is_empty()
            && self.state.pending_mcp_requests.is_empty()
            && self.composer_input.read(cx).value().trim().is_empty()
    }

    /// Forgets the model of a restored draft once the user has removed that draft, so that it
    /// cannot apply to whatever is written next.
    pub(super) fn drop_draft_model_if_composer_empty(&mut self, cx: &App) {
        if self.state.composer_draft_model.is_some()
            && self.state.composer_attachments.is_empty()
            && self.composer_input.read(cx).value().trim().is_empty()
        {
            self.state.composer_draft_model = None;
        }
    }

    /// Moves a failed first message into the composer, which the caller has checked is empty,
    /// together with the model it was written for. A Quick Ask prompt may use another model than
    /// the chat, and must not go to that chat's provider when it is sent again. The window's own
    /// model stays as it is, because later messages must not follow this one.
    pub(super) fn move_failed_send_to_composer(
        &mut self,
        request_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(failed) = self.state.take_failed_send(request_id) else {
            return;
        };
        self.state.composer_draft_model = Some(ModelSelection {
            provider_id: failed.provider_id,
            provider: failed.provider,
            model_id: failed.model_id,
        });
        self.state.composer_attachments = failed.attachments;
        if self.state.draft_knowledge_overrides.is_empty() {
            self.state.draft_knowledge_overrides = failed.knowledge_overrides;
        }
        self.replace_composer_text(failed.content, window, cx);
        self.schedule_composer_draft_save(cx);
    }

    /// Reopens a failed first message as an unsent draft in a blank chat, so sending it again
    /// creates a new conversation instead of posting into the one on screen.
    pub(crate) fn restore_failed_send(
        &mut self,
        request_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.composer_is_empty(cx) {
            self.state.push_notification(
                NotificationLevel::Info,
                "Composer Not Empty",
                if self.state.editing_message_id.is_some() {
                    "Send or cancel the message edit before restoring this message."
                } else {
                    "Send or clear the current draft before restoring this message."
                },
            );
            self.ensure_toast_timer(cx);
            cx.notify();
            return;
        }
        self.show_blank_chat(window, cx);
        self.state.artifact_pane.reset_for_conversation_change();
        self.state.pending_conversation_id = None;
        self.state.pending_create_request_id = None;
        self.move_failed_send_to_composer(request_id, window, cx);
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Drops a failed first message the user no longer wants.
    pub(crate) fn discard_failed_send(&mut self, request_id: u64, cx: &mut Context<Self>) {
        let _ = self.state.take_failed_send(request_id);
        cx.notify();
    }
}
