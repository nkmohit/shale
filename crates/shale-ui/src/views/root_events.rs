//! Applies the events of the engine to the root view.

use gpui_kit::{App, Context, Window};
use shale_core::{AppCommand, CoreEvent, ThemeAppearance};

use crate::state::SendMode;
use crate::theme::{
    apply_shale_theme_with_typography, apply_typography_settings, is_shale_theme_applied,
};

use super::{ExportQuestion, LastActiveWindow, ShaleRootView};

impl ShaleRootView {
    /// Applies a [`CoreEvent`] that every open window receives.
    ///
    /// Each window shows the toast it may cause, but only one announces it, so a screen reader does
    /// not read it once per window.
    pub fn apply_broadcast_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.toasts_announced_elsewhere = !self.speaks_for_all_windows(cx);
        self.apply_core_event(event, window, cx);
        self.state.toasts_announced_elsewhere = false;
    }

    /// Whether this is the window that announces shared toasts: the active one, or while another
    /// application is in front, the one that was active last. If that has closed, any single
    /// remaining window will do.
    fn speaks_for_all_windows(&self, cx: &App) -> bool {
        let open_windows = cx.windows();
        let is_open = |id: &gpui_kit::WindowId| open_windows.iter().any(|w| w.window_id() == *id);
        let speaker = cx
            .active_window()
            .map(|active| active.window_id())
            .or_else(|| cx.try_global::<LastActiveWindow>().map(|last| last.0))
            .filter(is_open)
            .or_else(|| open_windows.first().map(|w| w.window_id()));
        speaker == Some(self.window_handle.window_id())
    }

    /// Whether this is a standalone Quick Ask window without any text, answer or error.
    #[must_use]
    pub fn is_unused_quick_ask_window(&self, cx: &App) -> bool {
        let quick_ask = &self.state.quick_ask;
        self.state.standalone_quick_ask
            && !quick_ask.is_streaming
            && quick_ask.response.is_empty()
            && quick_ask.visible_reasoning().is_none()
            && quick_ask.error.is_none()
            && quick_ask.history.is_empty()
            && quick_ask.pending_over_budget_confirm.is_none()
            && self
                .quick_ask_input
                .as_ref()
                .is_none_or(|input| input.read(cx).value().trim().is_empty())
    }

    /// Whether this standalone Quick Ask window is waiting for a promoted chat to save.
    #[must_use]
    pub fn is_saving_standalone_quick_ask(&self) -> bool {
        self.standalone_save.is_some()
    }

    /// Applies an incoming [`CoreEvent`] from the background engine and synchronizes all widgets.
    pub fn apply_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            CoreEvent::ModelsUpdated { .. }
                | CoreEvent::ProvidersUpdated { .. }
                | CoreEvent::LocalRuntimesDiscovered { .. }
        ) {
            self.palette_model_rows.take();
        }
        if let Some(saving) = self.standalone_save {
            match &event {
                // Emitted after the write, so closing the only window (which quits the app)
                // can no longer cut the save off.
                CoreEvent::ConversationLoaded { tree } if tree.conversation().id == saving => {
                    if let Some(on_promote) = &self.on_promote_to_chat {
                        if !self.standalone_promote_dispatched {
                            self.standalone_promote_dispatched = true;
                            on_promote(self.window_handle.window_id(), saving);
                        }
                    } else {
                        window.remove_window();
                    }
                    return;
                }
                // This window draws no toasts. Show the failure next to the answer instead.
                // Other errors say nothing about this save, which may still succeed.
                CoreEvent::QuickAskPromotionFailed {
                    conversation_id,
                    error,
                } if *conversation_id == saving => {
                    self.standalone_save = None;
                    self.standalone_promote_dispatched = false;
                    self.standalone_save_failed = self.state.quick_ask.answered_prompt.is_some();
                    self.state
                        .quick_ask
                        .set_error(Some(format!("Could not save this chat: {error}")), None);
                    cx.notify();
                }
                _ => {}
            }
        }
        self.settle_quick_ask_promotion(&event);
        if matches!(event, CoreEvent::ArenaStarted { window_id, .. } if window_id == self.state.window_id)
        {
            self.bump_arena_entrance_generation();
        }
        if let CoreEvent::FolderSaveFinished {
            window_id,
            request_id,
            outcome,
        } = event
        {
            if window_id == self.state.window_id {
                self.finish_folder_save(request_id, outcome, window, cx);
            }
            return;
        }
        if self.redirect_late_attachment(&event) {
            return;
        }
        if let CoreEvent::SaveDestinationChecked {
            window_id,
            request_id,
            permission,
        } = event
        {
            if window_id == self.state.window_id
                && let Some(picked) = &mut self.picked_export
                && picked.request_id == request_id
            {
                picked.permission = permission;
            }
            return;
        }
        if let CoreEvent::ExportNeedsReplaceConfirmation {
            window_id,
            conversation_id,
            format,
            destination,
            existing,
        } = event
        {
            if window_id == self.state.window_id {
                self.export_questions.push_back(ExportQuestion {
                    conversation_id,
                    format,
                    destination,
                    existing,
                });
                // Otherwise the answer to the question on screen brings up this one.
                if self.export_questions.len() == 1 {
                    self.ask_before_replacing_export(window, cx);
                }
            }
            return;
        }
        if let CoreEvent::LibraryTransferUpdated { window_id, update } = event {
            if window_id == self.state.window_id {
                self.apply_library_update(*update, cx);
            }
            return;
        }
        if let CoreEvent::OpenUrlActionRequested { window_id, action } = event {
            if window_id.is_none_or(|id| id == self.state.window_id) {
                self.apply_open_url_action(action, window, cx);
            }
            return;
        }
        if let CoreEvent::ImportFileProposed {
            window_id,
            proposal,
        } = event
        {
            if window_id.is_none_or(|id| id == self.state.window_id) {
                self.enqueue_open_confirm(
                    crate::state::PendingOpenConfirm::ImportFile(proposal),
                    window,
                    cx,
                );
            }
            return;
        }
        if let CoreEvent::McpInstallProposed {
            window_id,
            proposal,
        } = event
        {
            if window_id.is_none_or(|id| id == self.state.window_id) {
                let claim_proposal_id = window_id.is_none().then(|| proposal.proposal_id.clone());
                if self.enqueue_open_confirm(
                    crate::state::PendingOpenConfirm::McpInstall(proposal),
                    window,
                    cx,
                ) && let Some(proposal_id) = claim_proposal_id
                {
                    self.emit_command(AppCommand::ClaimMcpInstall {
                        proposal_id,
                        window_id: self.state.window_id,
                    });
                }
            }
            return;
        }
        if let CoreEvent::AttachmentBlobLoaded {
            sha256,
            data_base64,
        } = event
        {
            let (previews, next_job, matched_attachment) = self
                .attachment_cache
                .get_mut()
                .on_blob_loaded(&sha256, data_base64.as_deref());
            if !previews.is_empty() {
                let mut preview_cache = self.composer_attachment_preview_cache.borrow_mut();
                for (id, fingerprint, preview) in previews {
                    preview_cache.insert_with_fingerprint(id, fingerprint, preview);
                }
            }
            if let Some(job) = next_job {
                let entity = cx.entity();
                super::attachments::start_decode(&entity, job, cx);
            }
            let matched_generated =
                self.on_generated_image_blob_loaded(&sha256, data_base64.as_deref(), cx);
            if matched_attachment || matched_generated {
                cx.notify();
            }
            return;
        }
        let previous_chat = self.state.active_conversation_id();
        let was_confirming_delete = self.state.pending_delete.is_some();
        let Some(event) = self.apply_mcp_context_event(event, window, cx) else {
            return;
        };
        // The slash menu keeps its selection by row, and new lists move the rows.
        let selected_slash_item = (self.state.slash_menu_open
            && matches!(
                event,
                CoreEvent::McpCatalogUpdated { .. } | CoreEvent::McpServersUpdated { .. }
            ))
        .then(|| {
            let draft = self.composer_input.read(cx).value();
            let items = self.state.filtered_slash_menu_items(&draft);
            (draft, items.get(self.state.slash_menu_selected).cloned())
        });
        self.refresh_untouched_rename_box(&event, window, cx);
        // Loaded sessions reach every window, but only the one that asked for it reopens it.
        let requested_arena_prompt = match &event {
            CoreEvent::ArenaSessionLoaded {
                window_id, session, ..
            } if *window_id == self.state.window_id
                && self.state.arena_history.pending_reopen == Some(session.id) =>
            {
                Some(session.prompt.clone())
            }
            _ => None,
        };
        let was_hydrated = self.state.preferences_hydrated;
        let draft_context = self.before_core_event(&event, window, cx);
        let is_load = matches!(
            event,
            CoreEvent::ConversationLoaded { .. } | CoreEvent::ConversationCreated { .. }
        );
        if is_load {
            // Save an unsent system prompt edit before another chat replaces it.
            self.bind_edited_conversation();
        }
        let shown_models = self
            .state
            .model_picker_target
            .is_some()
            .then(|| self.model_picker_matches(cx));
        let had_rating_note = self.state.rating_note_editor.is_some();
        let previous_language = self.state.language;
        let stored_language = match &event {
            CoreEvent::PreferencesLoaded { preferences } => Some(preferences.language),
            _ => None,
        };
        let mut effect = self.state.apply_engine_event(event);
        if let Some(stored) = stored_language {
            // The stored language is an old one if the chosen one could not be saved.
            self.state.language = crate::i18n::language_after_load(stored, cx);
        }
        if self.state.language != previous_language {
            self.apply_language(window, cx);
        }
        if had_rating_note {
            if self.state.rating_note_editor.is_none() {
                self.release_rating_note_focus(window, cx);
            }
            self.close_hidden_rating_note(window, cx);
        }
        if was_confirming_delete && self.state.pending_delete.is_none() {
            // The item is gone, and with it the focused dialog and the button that opened it.
            // Without a rendered focus target the workspace shortcuts would stop working.
            self.delete_confirm_previous_focus = None;
            self.focus_handle.focus(window, cx);
        }
        if effect.conversation_changed {
            self.clear_conversation_view_caches(cx);
        }
        if let Some((draft, selected)) = selected_slash_item {
            self.state.slash_menu_selected = self
                .state
                .filtered_slash_menu_items(&draft)
                .iter()
                .position(|item| Some(item) == selected.as_ref())
                .unwrap_or(0);
        }
        if is_load {
            // A chat that this window created starts with what the window shows.
            self.bind_edited_conversation();
        }
        if let Some(shown) = shown_models {
            self.keep_model_picker_selection(&shown, cx);
        }
        // The state keeps the request pending when it refuses the session.
        if let Some(prompt) = requested_arena_prompt
            && self.state.arena_history.pending_reopen.is_none()
        {
            self.reset_arena_scroll();
            self.restore_arena_prompt(prompt, window, cx);
        }
        // Covers every way to end up in another chat, including deletion. A window
        // without a chat that gets its first one keeps its draft and dictation.
        if previous_chat.is_some() && self.state.active_conversation_id() != previous_chat {
            self.cancel_dictation();
        }
        if let Some(text) = effect.restore_composer_text.take() {
            self.replace_composer_text(text, window, cx);
        }
        if let Some((conversation_id, message_id)) = effect.reveal_message {
            self.emit_command(AppCommand::RevealMessage {
                conversation_id,
                message_id,
            });
        }
        if let Some(ref edit_id) = self.editing_mcp_server_id
            && !self.state.mcp_servers.iter().any(|(c, _)| c.id == *edit_id)
        {
            self.cancel_edit_mcp_server(window, cx);
        }
        self.sync_elicitation_drafts(window, cx);
        if let Some(count) = effect.reset_scroller {
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                if let Some(row_ix) = effect.scroll_to_row {
                    s.scroll_to_item(row_ix, cx);
                } else if effect.scroll_to_end && count > 0 {
                    s.scroll_to_end(cx);
                }
            });
        } else {
            let remeasure_rows = effect.remeasure_rows();
            if !remeasure_rows.is_empty() {
                self.scroller.update(cx, |s, cx| {
                    for row_ix in remeasure_rows {
                        s.remeasure_items(row_ix..row_ix + 1, cx);
                    }
                });
            }
        }
        if let Some(theme) = effect.imported_theme {
            apply_shale_theme_with_typography(
                &theme,
                self.state.ui_font_scale,
                self.state.prose_size_px,
                self.state.code_size_px,
                cx,
            );
        }
        if effect.apply_preferences_theme && !was_hydrated && self.state.artifact_pane.open {
            // A pane left open by the last session needs the same room as one opened now.
            self.auto_collapse_inspector_for_artifact_pane(window);
        }
        if effect.conversation_changed || effect.refresh_inspected_request {
            self.maybe_load_inspected_request(window, cx);
        }
        if effect.apply_preferences_theme {
            let theme = match self.state.active_theme() {
                // An imported theme can reach a secondary window after the preferences naming
                // it. Keep the app-wide theme then; `ThemesImported` applies the real one.
                None if self.state.inherit_global_theme => None,
                None => Some(self.state.effective_theme()),
                found => found,
            };
            if let Some(theme) = theme {
                if !is_shale_theme_applied(
                    &theme.name,
                    theme.appearance == ThemeAppearance::Dark,
                    self.state.ui_font_scale,
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    cx,
                ) {
                    apply_shale_theme_with_typography(
                        &theme,
                        self.state.ui_font_scale,
                        self.state.prose_size_px,
                        self.state.code_size_px,
                        cx,
                    );
                }
            } else {
                apply_typography_settings(
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    self.state.ui_font_scale,
                    cx,
                );
            }
            crate::theme::set_always_visible_focus_rings_global(
                self.state.always_visible_focus_rings,
                cx,
            );
        }
        if effect.apply_keybindings {
            self.apply_in_app_keybindings(cx);
        }
        if let Some(mode) = effect.sync_send_mode {
            let submit_on_enter = mode == SendMode::EnterSends;
            self.composer_input
                .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
            if let Some(arena_input) = &self.arena_composer_input {
                arena_input.update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
            }
        }
        if let Some(budget) = effect.sync_monthly_budget
            && let Some(monthly_budget_input) = &self.monthly_budget_input
        {
            let formatted = format!("{budget:.2}");
            if monthly_budget_input.read(cx).value().as_ref() != formatted.as_str() {
                monthly_budget_input.update(cx, |s, cx| s.set_value(formatted, window, cx));
            }
        }
        if effect.sync_knowledge_embeddings {
            if let Some(endpoint_input) = &self.knowledge_embed_endpoint_input {
                let endpoint = self.state.knowledge_embeddings.endpoint_url.clone();
                if endpoint_input.read(cx).value().as_ref() != endpoint.as_str() {
                    endpoint_input.update(cx, |s, cx| s.set_value(endpoint, window, cx));
                }
            }
            if let Some(model_input) = &self.knowledge_embed_model_input {
                let model = self.state.knowledge_embeddings.model.clone();
                if model_input.read(cx).value().as_ref() != model.as_str() {
                    model_input.update(cx, |s, cx| s.set_value(model, window, cx));
                }
            }
        }
        if effect.persist_preferences {
            self.persist_preferences();
        }
        if let Some(preset) = effect.unsaved_preset
            && self.is_preset_editor_empty(cx)
        {
            self.fill_preset_editor(&preset, window, cx);
        }
        if effect.sync_web_search {
            let url = self.state.web_search.searxng_url.clone();
            // An input that does not exist yet starts with the saved URL.
            if let Some(input) = &self.web_search_url_input
                && input.read(cx).value().as_ref() != url.as_str()
            {
                input.update(cx, |s, cx| s.set_value(url, window, cx));
            }
        }
        if effect.sync_voice
            && let Some(inputs) = &self.voice_inputs
        {
            inputs.sync(&self.state.voice, window, cx);
        }
        if let Some(transcript) = effect.insert_dictation {
            self.insert_dictation(&transcript, window, cx);
        }
        if effect.sync_provider_urls {
            self.sync_provider_url_widgets(window, cx);
        }
        if effect.sync_provider_prices {
            self.sync_provider_price_inputs(window, cx);
        }
        if effect.sync_secret_store_placeholders {
            self.sync_secret_store_placeholders(window, cx);
        }
        if effect.sync_model_params {
            self.sync_model_param_widgets(window, cx);
        }
        if let Some(conversation_id) = effect.reload_conversation {
            self.emit_command(AppCommand::SelectConversation { conversation_id });
        }
        if let Some((conversation_id, overrides)) = effect.persist_knowledge_overrides {
            for (folder_id, enabled) in overrides {
                self.emit_command(AppCommand::SetConversationKnowledgeFolder {
                    conversation_id,
                    folder_id,
                    enabled: Some(enabled),
                });
            }
        }
        self.after_core_event(&draft_context, window, cx);
        if let Some(prompt) = effect.returned_arena_prompt {
            self.restore_returned_arena_prompt(prompt, window, cx);
        }
        if effect.repeat_global_search {
            let limit = self.state.global_search_repeat_limit();
            let cmd = self.state.repeat_global_search(limit);
            self.emit_command(cmd);
        }
        if let Some(request_id) = effect.restore_failed_send
            && self.composer_is_empty(cx)
        {
            self.move_failed_send_to_composer(request_id, window, cx);
        }
        if effect.open_quick_ask {
            if self.state.standalone_quick_ask {
                window.activate_window();
                let qa_input = self.ensure_quick_ask_input(window, cx);
                qa_input.update(cx, |input, cx| input.focus(window, cx));
            } else {
                cx.activate(true);
                window.activate_window();
                self.open_quick_ask(window, cx);
            }
        }
        if let Some(activity) = effect.activity {
            self.report_activity(activity, window, cx);
        }
        self.open_requested_activity(window, cx);
        self.withdraw_settled_notifications(cx);
        self.sync_live_rss_visibility(window);
        self.sync_frame_sampler(window, cx);
        self.ensure_toast_timer(cx);
        if let Some(probe) = &self.latency_probe {
            probe.maybe_start_if_dataset_ready(
                &cx.entity().downgrade(),
                self.state.active_message_count(),
                window,
            );
        }
        cx.notify();
    }

    /// Shows a new title in an open rename box that still holds the old one unchanged. Deleting
    /// the message behind an automatic title replaces the title, and confirming the box would
    /// otherwise bring the old one back.
    fn refresh_untouched_rename_box(
        &mut self,
        event: &CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CoreEvent::ConversationUpdated { conversation } = event else {
            return;
        };
        if self.state.renaming_conversation_id != Some(conversation.id) {
            return;
        }
        let Some(rename_input) = &self.rename_input else {
            return;
        };
        let untouched = self.state.conversations.iter().any(|summary| {
            summary.id == conversation.id
                && summary.title != conversation.title
                && rename_input.read(cx).value().as_ref() == summary.title
        });
        if untouched {
            let title = conversation.title.clone();
            rename_input.update(cx, |input, cx| input.set_value(title, window, cx));
        }
    }

    /// Drops state that events this window has missed may have made wrong. Call it before
    /// asking the engine for the current state with [`AppCommand::SyncWindowState`].
    pub fn forget_after_missed_events(&mut self, cx: &mut Context<Self>) {
        if self.state.forget_after_missed_events() {
            let limit = self.state.global_search_repeat_limit();
            let cmd = self.state.repeat_global_search(limit);
            self.emit_command(cmd);
        }
        cx.notify();
    }
}
