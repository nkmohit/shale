//! Applies the events of the engine to the root view.

use gpui_kit::{App, AppContext as _, Context, Entity, Subscription, Window};
use shale_core::{AppCommand, ConversationId, CoreEvent, MessageId, ThemeAppearance};

use crate::state::SendMode;
use crate::theme::{
    apply_shale_theme_with_typography, apply_typography_settings, is_shale_theme_applied,
};

use super::{ExportQuestion, LastActiveWindow, ShaleRootView};

/// Scoped stream-text lifecycle action derived from an incoming [`CoreEvent`] before
/// [`ShaleUiState::apply_engine_event`] consumes it.
enum StreamTextAction {
    None,
    Finish {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    TextMovedToReasoning {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    MessageDeleted {
        conversation_id: ConversationId,
    },
    ConversationDeleted {
        conversation_id: ConversationId,
    },
    ConversationLoaded {
        conversation_id: ConversationId,
    },
    ConversationMutated {
        conversation_id: ConversationId,
    },
    Delta {
        conversation_id: ConversationId,
        message_id: MessageId,
        is_assistant: bool,
        was_already_streaming: bool,
        prev_len: usize,
        has_text_delta: bool,
        has_reasoning_delta: bool,
    },
}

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
        let stream_text_action = match &event {
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                ..
            }
            | CoreEvent::StreamError {
                conversation_id,
                message_id,
                ..
            } => StreamTextAction::Finish {
                conversation_id: *conversation_id,
                message_id: *message_id,
            },
            CoreEvent::StreamTextWasReasoning {
                conversation_id,
                message_id,
                ..
            } => StreamTextAction::TextMovedToReasoning {
                conversation_id: *conversation_id,
                message_id: *message_id,
            },
            CoreEvent::MessageDeleted {
                conversation_id, ..
            } => StreamTextAction::MessageDeleted {
                conversation_id: *conversation_id,
            },
            CoreEvent::ConversationDeleted { conversation_id } => {
                StreamTextAction::ConversationDeleted {
                    conversation_id: *conversation_id,
                }
            }
            CoreEvent::ConversationLoaded { tree }
            | CoreEvent::ConversationCreated { tree, .. } => StreamTextAction::ConversationLoaded {
                conversation_id: tree.conversation().id,
            },
            CoreEvent::MessageAdded {
                conversation_id, ..
            }
            | CoreEvent::BranchesAdded {
                conversation_id, ..
            } => StreamTextAction::ConversationMutated {
                conversation_id: *conversation_id,
            },
            CoreEvent::ConversationUpdated { conversation } => {
                StreamTextAction::ConversationMutated {
                    conversation_id: conversation.id,
                }
            }
            CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                reasoning_delta,
            } if self.state.active_conversation_id() == Some(*conversation_id) => self
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.get(*message_id))
                .map_or(StreamTextAction::None, |msg| StreamTextAction::Delta {
                    conversation_id: *conversation_id,
                    message_id: *message_id,
                    is_assistant: msg.role == shale_core::Role::Assistant,
                    was_already_streaming: msg.status == shale_core::MessageStatus::Streaming,
                    prev_len: msg.content.len(),
                    has_text_delta: !text_delta.is_empty(),
                    has_reasoning_delta: reasoning_delta.is_some(),
                }),
            _ => StreamTextAction::None,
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
        let mut defer_stream_notify = false;
        match stream_text_action {
            StreamTextAction::None => {}
            StreamTextAction::Finish {
                conversation_id,
                message_id,
            } => {
                self.finish_managed_stream_text_view(conversation_id, message_id, cx);
            }
            StreamTextAction::TextMovedToReasoning {
                conversation_id,
                message_id,
            } => {
                if self.streaming_text_view.as_ref().is_some_and(|m| {
                    m.conversation_id == conversation_id && m.message_id == message_id
                }) {
                    self.streaming_text_view = None;
                    self.sync_streaming_text_view(cx);
                }
            }
            StreamTextAction::MessageDeleted { conversation_id } => {
                if self.state.active_conversation_id() == Some(conversation_id)
                    || self
                        .streaming_text_view
                        .as_ref()
                        .is_some_and(|m| m.conversation_id == conversation_id)
                {
                    self.sync_streaming_text_view(cx);
                }
            }
            StreamTextAction::ConversationDeleted { conversation_id } => {
                if self
                    .streaming_text_view
                    .as_ref()
                    .is_some_and(|m| m.conversation_id == conversation_id)
                {
                    self.streaming_text_view = None;
                }
            }
            StreamTextAction::ConversationLoaded { conversation_id } => {
                if effect.conversation_changed {
                    self.sync_streaming_text_view(cx);
                } else if self.state.active_conversation_id() == Some(conversation_id) {
                    self.reconcile_managed_stream_after_reload(conversation_id, cx);
                }
            }
            StreamTextAction::ConversationMutated { conversation_id } => {
                if self.state.active_conversation_id() == Some(conversation_id)
                    || self
                        .streaming_text_view
                        .as_ref()
                        .is_some_and(|m| m.conversation_id == conversation_id)
                {
                    self.sync_streaming_text_view(cx);
                }
            }
            StreamTextAction::Delta {
                conversation_id,
                message_id,
                is_assistant,
                was_already_streaming,
                prev_len,
                has_text_delta,
                has_reasoning_delta,
            } => {
                defer_stream_notify = self.feed_managed_stream_delta(
                    conversation_id,
                    message_id,
                    is_assistant,
                    was_already_streaming,
                    prev_len,
                    has_text_delta,
                    has_reasoning_delta,
                    &effect,
                    cx,
                );
            }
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
        } else if !defer_stream_notify {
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
        if !defer_stream_notify {
            cx.notify();
        }
    }

    /// Attaches a filtered observer to `state` that remeasures the message row and notifies
    /// [`ShaleRootView`] only when a new parsed document actually commits (`RenderedText` changes),
    /// ignoring 30 Hz `stream_fade` ticks, hover changes, and selection drags.
    ///
    /// Once a finished message's final background parse commits, the observer drops itself so
    /// the retained finished [`TextViewState`] incurs zero observer overhead.
    fn observe_managed_stream_text(
        state: &Entity<gpui_kit::base::text::TextViewState>,
        conversation_id: ConversationId,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let mut last_rendered = state.read(cx).rendered_text();
        cx.observe(state, move |this, state, cx| {
            let current = state.read(cx).rendered_text();
            if current == last_rendered {
                return;
            }
            let current_source_len = current.source().len();
            let is_parsing = state.read(cx).is_parsing();
            last_rendered = current;
            if this.state.active_conversation_id() == Some(conversation_id)
                && let Some(row_ix) = this.state.active_row_index(message_id)
            {
                this.scroller.update(cx, |s, cx| {
                    s.remeasure_items(row_ix..row_ix + 1, cx);
                });
            }
            if let Some(managed) = this.streaming_text_view.as_mut()
                && managed.conversation_id == conversation_id
                && managed.message_id == message_id
                && let Some(expected_len) = managed.settle_chunk_len
                && !is_parsing
                && current_source_len == expected_len
            {
                managed.settle_chunk_len = None;
                managed.observer = None;
            }
            cx.notify();
        })
    }

    /// Ensures [`Self::streaming_text_view`] tracks the active-branch streaming assistant
    /// message (if any) so incoming `StreamDelta` chunks can feed `TextViewState` directly,
    /// while preserving a retained finished `TextViewState` so long replies do not blank.
    pub(crate) fn sync_streaming_text_view(&mut self, cx: &mut Context<Self>) {
        let target =
            self.state.active_tree.as_ref().and_then(|tree| {
                let conv_id = tree.conversation().id;
                let msg_id = self.state.streaming_message_id()?;
                // Only manage a message on the currently visible active branch.
                self.state.active_row_index(msg_id)?;
                let msg = tree.get(msg_id)?;
                (msg.role == shale_core::Role::Assistant && msg.status.is_in_progress())
                    .then_some((conv_id, msg_id, msg.content.clone()))
            });

        let Some((conversation_id, message_id, content)) = target else {
            // Keep a retained finished `ManagedStreamTextView` if its message is still visible
            // on the active branch of the active conversation with unchanged length; drop it
            // when leaving the chat/branch, deleting the message, or if it was still streaming
            // on a branch we just switched away from.
            let keep_retained = self.streaming_text_view.as_ref().is_some_and(|existing| {
                self.state.active_conversation_id() == Some(existing.conversation_id)
                    && self.state.active_row_index(existing.message_id).is_some()
                    && self
                        .state
                        .active_tree
                        .as_ref()
                        .and_then(|tree| tree.get(existing.message_id))
                        .is_some_and(|msg| {
                            msg.role == shale_core::Role::Assistant
                                && !msg.status.is_in_progress()
                                && existing.synced_len == msg.content.len()
                        })
            });
            if !keep_retained {
                self.streaming_text_view = None;
            }
            return;
        };

        if let Some(existing) = self.streaming_text_view.as_mut()
            && existing.conversation_id == conversation_id
            && existing.message_id == message_id
            && existing.synced_len == content.len()
        {
            let state = existing.state.clone();
            let need_rich =
                existing.in_rich_mode || super::rich_blocks::may_contain_rich_blocks(&content);
            if need_rich {
                let Some(chunk0) = super::rich_blocks::first_rich_markdown_chunk(&content, true)
                else {
                    self.streaming_text_view = None;
                    return;
                };
                existing.in_rich_mode = true;
                state.update(cx, |s, cx| s.set_text(&chunk0, cx));
            }
            existing.settle_chunk_len = None;
            if existing.observer.is_none() {
                let observer =
                    Self::observe_managed_stream_text(&state, conversation_id, message_id, cx);
                if let Some(managed) = self.streaming_text_view.as_mut() {
                    managed.observer = Some(observer);
                }
            }
            return;
        }

        let in_rich_mode = super::rich_blocks::may_contain_rich_blocks(&content);
        let initial_chunk = if in_rich_mode {
            super::rich_blocks::first_rich_markdown_chunk(&content, true)
        } else {
            Some(content.clone())
        };
        let Some(initial_text) = initial_chunk else {
            self.streaming_text_view = None;
            return;
        };

        let state = cx.new(|cx| gpui_kit::base::text::TextViewState::markdown(&initial_text, cx));
        let observer = Self::observe_managed_stream_text(&state, conversation_id, message_id, cx);
        self.streaming_text_view = Some(super::ManagedStreamTextView {
            conversation_id,
            message_id,
            state,
            synced_len: content.len(),
            in_rich_mode,
            mounted_once: std::cell::Cell::new(false),
            settle_chunk_len: None,
            observer: Some(observer),
        });
    }

    /// Settles and retains [`Self::streaming_text_view`] when its managed message finishes or
    /// errors: drops the observer (once any pending parse lands), reconciles chunk 0 for
    /// `is_streaming = false`, and keeps the `Entity<TextViewState>` alive so >4 KiB replies
    /// never blank, collapse height, jump scroll, or lose selection.
    fn finish_managed_stream_text_view(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .streaming_text_view
            .as_ref()
            .is_some_and(|m| m.conversation_id == conversation_id && m.message_id == message_id);
        if !matches {
            return;
        }

        let content = {
            if self.state.active_conversation_id() != Some(conversation_id)
                || self.state.active_row_index(message_id).is_none()
            {
                self.streaming_text_view = None;
                return;
            }
            let Some(msg) = self
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.get(message_id))
                .filter(|msg| msg.role == shale_core::Role::Assistant)
            else {
                self.streaming_text_view = None;
                return;
            };
            msg.content.clone()
        };

        let Some(managed) = self.streaming_text_view.as_mut() else {
            return;
        };
        let state = managed.state.clone();
        // Drop the observer before reconciling so a synchronous `set_text` does not fire a
        // duplicate notify on top of `StreamFinished`/`StreamError`'s own redraw.
        managed.observer = None;
        managed.settle_chunk_len = None;

        let need_rich =
            managed.in_rich_mode || super::rich_blocks::may_contain_rich_blocks(&content);
        let expected_chunk = if need_rich {
            let Some(chunk0) = super::rich_blocks::first_rich_markdown_chunk(&content, false)
            else {
                self.streaming_text_view = None;
                return;
            };
            managed.in_rich_mode = true;
            managed.synced_len = content.len();
            state.update(cx, |s, cx| s.set_text(&chunk0, cx));
            chunk0
        } else {
            if managed.synced_len != content.len() {
                state.update(cx, |s, cx| s.set_text(&content, cx));
                managed.synced_len = content.len();
            }
            content
        };

        let parse_settled = {
            let state_ref = state.read(cx);
            !state_ref.is_parsing() && state_ref.rendered_text().source() == expected_chunk
        };
        if !parse_settled {
            let observer =
                Self::observe_managed_stream_text(&state, conversation_id, message_id, cx);
            if let Some(managed) = self.streaming_text_view.as_mut() {
                managed.settle_chunk_len = Some(expected_chunk.len());
                managed.observer = Some(observer);
            }
        }
    }

    /// Reconciles [`Self::streaming_text_view`] after `ConversationLoaded`/`ConversationCreated`
    /// reloads the already-active conversation in place: identical content (such as another window
    /// opening the same streaming chat) is a zero-work no-op, whereas replaced content updates the
    /// retained `TextViewState` without stale-length collisions.
    fn reconcile_managed_stream_after_reload(
        &mut self,
        conversation_id: ConversationId,
        cx: &mut Context<Self>,
    ) {
        let Some(managed_msg_id) = self
            .streaming_text_view
            .as_ref()
            .filter(|m| m.conversation_id == conversation_id)
            .map(|m| m.message_id)
        else {
            self.streaming_text_view = None;
            self.sync_streaming_text_view(cx);
            return;
        };

        // If a different message on the active branch is now streaming, switch to it.
        if let Some(streaming_id) = self.state.streaming_message_id()
            && self.state.active_row_index(streaming_id).is_some()
            && streaming_id != managed_msg_id
        {
            self.streaming_text_view = None;
            self.sync_streaming_text_view(cx);
            return;
        }

        let reloaded = self.state.active_row_index(managed_msg_id).and_then(|_| {
            let msg = self.state.active_tree.as_ref()?.get(managed_msg_id)?;
            (msg.role == shale_core::Role::Assistant)
                .then(|| (msg.content.clone(), msg.status.is_in_progress()))
        });
        let Some((content, is_streaming)) = reloaded else {
            self.streaming_text_view = None;
            self.sync_streaming_text_view(cx);
            return;
        };

        let in_rich_mode = super::rich_blocks::may_contain_rich_blocks(&content);
        let expected_chunk = if in_rich_mode {
            super::rich_blocks::first_rich_markdown_chunk(&content, is_streaming)
        } else {
            Some(content.clone())
        };
        let Some(expected_chunk) = expected_chunk else {
            self.streaming_text_view = None;
            return;
        };

        let Some(managed) = self.streaming_text_view.as_mut() else {
            return;
        };
        let state = managed.state.clone();
        managed.in_rich_mode = in_rich_mode;
        managed.synced_len = content.len();
        managed.settle_chunk_len = None;
        if !is_streaming {
            managed.observer = None;
        }
        state.update(cx, |s, cx| s.set_text(&expected_chunk, cx));

        if is_streaming {
            if self
                .streaming_text_view
                .as_ref()
                .is_some_and(|m| m.observer.is_none())
            {
                let observer =
                    Self::observe_managed_stream_text(&state, conversation_id, managed_msg_id, cx);
                if let Some(managed) = self.streaming_text_view.as_mut() {
                    managed.observer = Some(observer);
                }
            }
        } else {
            let parse_settled = {
                let state_ref = state.read(cx);
                !state_ref.is_parsing() && state_ref.rendered_text().source() == expected_chunk
            };
            if !parse_settled {
                let observer =
                    Self::observe_managed_stream_text(&state, conversation_id, managed_msg_id, cx);
                if let Some(managed) = self.streaming_text_view.as_mut() {
                    managed.settle_chunk_len = Some(expected_chunk.len());
                    managed.observer = Some(observer);
                }
            }
        }
    }

    /// Feeds an active-branch `StreamDelta` directly into the managed [`TextViewState`].
    ///
    /// Returns `true` when the immediate `remeasure_items` + `cx.notify()` can be skipped
    /// because the `TextViewState` observer will remeasure and notify once the incremental
    /// parse lands, avoiding a wasted stale frame on every token.
    #[allow(clippy::too_many_arguments)]
    fn feed_managed_stream_delta(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        is_assistant: bool,
        was_already_streaming: bool,
        prev_len: usize,
        has_text_delta: bool,
        has_reasoning_delta: bool,
        effect: &crate::state::CoreEventEffect,
        cx: &mut Context<Self>,
    ) -> bool {
        if !is_assistant || self.state.active_row_index(message_id).is_none() {
            return false;
        }

        let managed_matches = self
            .streaming_text_view
            .as_ref()
            .is_some_and(|m| m.conversation_id == conversation_id && m.message_id == message_id);
        if !managed_matches {
            self.sync_streaming_text_view(cx);
            return false;
        }

        // Re-attach the observer if this message was retained after finishing (e.g., resumed
        // via `AppCommand::ContinueReply`) so subsequent incremental parses remeasure cleanly.
        let needs_observer = self
            .streaming_text_view
            .as_ref()
            .is_some_and(|m| m.observer.is_none());
        if let Some(managed) = self.streaming_text_view.as_mut() {
            managed.settle_chunk_len = None;
        }
        if needs_observer
            && let Some(state) = self.streaming_text_view.as_ref().map(|m| m.state.clone())
        {
            let observer =
                Self::observe_managed_stream_text(&state, conversation_id, message_id, cx);
            if let Some(managed) = self.streaming_text_view.as_mut() {
                managed.observer = Some(observer);
            }
        }

        // Skip `first_rich_markdown_chunk` + `set_text` on reasoning-only deltas when the
        // message was already streaming (`msg.content` and `is_streaming` are both unchanged).
        // When resuming from a finished state (`!was_already_streaming`, such as `ContinueReply`'s
        // empty delta), only reconcile chunk 0 if the message is in rich mode.
        if !has_text_delta {
            if !was_already_streaming {
                let (content_len, is_rich_now, chunk0_if_rich) = {
                    let Some(msg) = self
                        .state
                        .active_tree
                        .as_ref()
                        .and_then(|tree| tree.get(message_id))
                    else {
                        self.streaming_text_view = None;
                        return false;
                    };
                    let was_rich = self
                        .streaming_text_view
                        .as_ref()
                        .is_some_and(|m| m.in_rich_mode);
                    let is_rich =
                        was_rich || super::rich_blocks::may_contain_rich_blocks(&msg.content);
                    let chunk0 = is_rich
                        .then(|| super::rich_blocks::first_rich_markdown_chunk(&msg.content, true))
                        .flatten();
                    (msg.content.len(), is_rich, chunk0)
                };
                if is_rich_now {
                    if let Some(chunk0) = chunk0_if_rich
                        && let Some(managed) = self.streaming_text_view.as_mut()
                    {
                        managed.in_rich_mode = true;
                        managed.synced_len = content_len;
                        let state = managed.state.clone();
                        state.update(cx, |s, cx| s.set_text(&chunk0, cx));
                    } else {
                        self.streaming_text_view = None;
                    }
                } else if self
                    .streaming_text_view
                    .as_ref()
                    .is_some_and(|m| m.synced_len != content_len)
                {
                    self.streaming_text_view = None;
                    self.sync_streaming_text_view(cx);
                }
            }
            return false;
        }

        let (content_len, is_rich_now, chunk0_if_rich) = {
            let Some(msg) = self
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.get(message_id))
            else {
                self.streaming_text_view = None;
                return false;
            };
            let is_rich = super::rich_blocks::may_contain_rich_blocks(&msg.content);
            let chunk0 = is_rich
                .then(|| super::rich_blocks::first_rich_markdown_chunk(&msg.content, true))
                .flatten();
            (msg.content.len(), is_rich, chunk0)
        };

        if is_rich_now {
            // Keep the existing `TextViewState` alive as chunk 0 so long replies never blank
            // across a plain-to-rich transition (`$$` or `mermaid` arriving mid-stream).
            if let Some(chunk0) = chunk0_if_rich
                && let Some(managed) = self.streaming_text_view.as_mut()
            {
                managed.in_rich_mode = true;
                managed.synced_len = content_len;
                let state = managed.state.clone();
                state.update(cx, |s, cx| s.set_text(&chunk0, cx));
            } else {
                self.streaming_text_view = None;
            }
            return false;
        }

        let (state, mounted, synced_ok) = match self.streaming_text_view.as_mut() {
            Some(managed) => {
                let ok = !managed.in_rich_mode && managed.synced_len == prev_len;
                if ok {
                    managed.synced_len = content_len;
                }
                (managed.state.clone(), managed.mounted_once.get(), ok)
            }
            None => return false,
        };

        if !synced_ok {
            // Content diverged from our tracked prefix; rebuild cleanly and notify normally.
            self.streaming_text_view = None;
            self.sync_streaming_text_view(cx);
            return false;
        }

        let Some(delta) = self
            .state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
            .and_then(|msg| msg.content.get(prev_len..))
            .filter(|delta| !delta.is_empty())
        else {
            return false;
        };

        let can_defer = mounted
            && was_already_streaming
            && !has_reasoning_delta
            && self.state.mode == crate::state::AppMode::Chat
            && !self.state.in_chat_find_open
            && !self.state.artifact_pane.open
            && !self.state.context_budget_popover_open
            && effect.reset_scroller.is_none()
            && effect.extra_remeasure_rows.is_empty()
            && effect.activity.is_none()
            && !effect.conversation_changed;

        state.update(cx, |s, cx| {
            if prev_len == 0 && delta.len() <= 4096 {
                s.set_text(delta, cx);
            } else {
                s.push_str(delta, cx);
            }
        });

        can_defer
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
        self.streaming_text_view = None;
        if self.state.forget_after_missed_events() {
            let limit = self.state.global_search_repeat_limit();
            let cmd = self.state.repeat_global_search(limit);
            self.emit_command(cmd);
        }
        cx.notify();
    }
}
