//! Sends a message, asks before paid requests, stops replies, and edits, branches and deletes
//! messages.

use gpui_kit::{App, ClipboardItem, Context, Focusable as _, Window};
use shale_core::markdown::last_fenced_code_block;
use shale_core::{AppCommand, ConversationId, MessageId, MessageStatus, NotificationLevel, Role};

use super::approval_keys::ApprovalKeyGuard;
use crate::state::{
    AppMode, ModelSelection, PaidAction, PendingSend, SidebarDisplayRow, SidebarFocusTarget,
};

use super::{ShaleRootView, SlashSubmission};

#[derive(Default, Clone, Copy)]
struct SendOverrides {
    bypass_budget: bool,
    bypass_context: bool,
    compact_first: bool,
}

impl ShaleRootView {
    pub(crate) fn cancel_edit_and_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.state.end_message_edit() {
            self.replace_composer_text(draft, window, cx);
        }
    }

    /// Loads `message_id` into the composer for Edit & Branch, setting any unsent draft aside.
    pub(crate) fn start_edit_and_branch(
        &mut self,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_text = self.composer_input.read(cx).value();
        if let Some(content) = self.state.begin_message_edit(message_id, &current_text) {
            self.replace_composer_text(content, window, cx);
            self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    /// Shows `text` in the composer after its draft was swapped, with the caret at the end so that
    /// typing continues it. Focus does not move, because background events also swap drafts.
    pub(crate) fn replace_composer_text(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(mut cache) = self.composer_attachment_preview_cache.try_borrow_mut() {
            cache.clear();
        }
        self.composer_input.update(cx, |s, cx| {
            let end = text.len();
            s.set_value(text, window, cx);
            // `set_value` leaves a multi-line caret at 0; `set_cursor_position` would take focus.
            s.set_selected_range(end..end, cx);
        });
        cx.notify();
    }

    pub(crate) fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_composer_inner(SendOverrides::default(), window, cx);
    }

    /// Confirms the composer banner: replays the held command, or sends the draft.
    pub(crate) fn confirm_over_budget_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.pending_paid_command.is_some() {
            self.confirm_paid_command(window, cx);
        } else if std::mem::take(&mut self.state.pending_over_budget_confirm) {
            self.submit_composer_inner(
                SendOverrides {
                    bypass_budget: true,
                    ..SendOverrides::default()
                },
                window,
                cx,
            );
        }
    }

    /// Sends the held draft even though it exceeds the active model's known context window.
    pub(crate) fn send_over_context_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let bypass_budget = self.state.pending_over_context_bypass_budget;
        self.state.clear_over_context_confirm();
        self.submit_composer_inner(
            SendOverrides {
                bypass_budget,
                bypass_context: true,
                ..SendOverrides::default()
            },
            window,
            cx,
        );
    }

    /// Compacts the active branch first and then queues the held draft behind the compaction run.
    pub(crate) fn compact_and_send_over_context(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bypass_budget = self.state.pending_over_context_bypass_budget;
        self.state.clear_over_context_confirm();
        self.submit_composer_inner(
            SendOverrides {
                bypass_budget,
                bypass_context: true,
                compact_first: true,
            },
            window,
            cx,
        );
    }

    /// Replays the held command, unless what it was built from changed since it was held.
    pub(crate) fn confirm_paid_command(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.state.drop_stale_over_budget_confirms();
        // The preset may have been deleted while the command waited.
        if self.state.pending_paid_command.is_some() && self.refuse_missing_preset(cx) {
            self.state.pending_paid_command = None;
            return;
        }
        if let Some(pending) = self.state.pending_paid_command.take() {
            self.dispatch_paid_command(pending.command, cx);
        }
        cx.notify();
    }

    /// Emits a command that calls a model on the open conversation, or holds it
    /// behind the over-budget banner until the user confirms.
    pub(crate) fn request_paid_command(
        &mut self,
        action: PaidAction,
        conversation_id: ConversationId,
        command: AppCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.command_requires_over_budget_confirm(&command) {
            self.state.pending_paid_command = None;
            self.dispatch_paid_command(command, cx);
            return;
        }
        // Shortcuts and the command palette also work outside Chat, where the composer
        // (and so its banner) is not visible. An open Quick Ask card shows the banner itself:
        // changing the mode would close the card and stop an answer that is still streaming.
        if self.state.mode != AppMode::Chat && !self.state.quick_ask_open {
            self.set_mode(AppMode::Chat, window, cx);
        }
        self.state.context_budget_popover_open = false;
        self.state
            .hold_paid_command(action, conversation_id, command);
        cx.notify();
    }

    fn dispatch_paid_command(&mut self, command: AppCommand, cx: &mut Context<Self>) {
        // Compaction progress starts only when the command is really sent, never while held.
        if let AppCommand::CompactBranch {
            conversation_id, ..
        } = &command
        {
            self.state.begin_compaction(*conversation_id);
            self.state.context_budget_popover_open = false;
        }
        if matches!(command, AppCommand::Regenerate { .. }) {
            self.emit_navigation(command);
        } else {
            self.emit_command(command);
        }
        cx.notify();
    }

    /// Drops the staged images the active text-only model cannot read, then sends the rest.
    /// With nothing else to send, only the images are removed.
    pub(crate) fn send_without_unsupported_images(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_text_only_images_confirm = false;
        self.state
            .composer_attachments
            .retain(|a| !a.has_image_data());
        self.state.preview_attachment_id = None;
        self.submit_composer_inner(SendOverrides::default(), window, cx);
        cx.notify();
    }

    fn submit_composer_inner(
        &mut self,
        overrides: SendOverrides,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.pending_image_conversions.is_empty() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Image Still Processing",
                "The pasted image is being converted. Send again once it is attached.",
            );
            cx.notify();
            return;
        }
        let mut content = self.composer_input.read(cx).value().trim().to_owned();
        if content.is_empty() {
            if self.state.composer_attachments.is_empty() {
                return;
            }
            // The attachments belong to the prompt that is still being filled in.
            if let Some(active) = &self.active_prompt_vars {
                let command = active.source.label();
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Message not sent",
                    format!("Insert or cancel {command} before you send the attachments."),
                );
                cx.notify();
                return;
            }
        }
        if self.refuse_missing_preset(cx) {
            return;
        }
        // An edit of a message that is about to go would fail after the composer was cleared, so
        // stop before that. An ordinary message waits behind the deletion in the engine.
        if self.state.editing_message_id.is_some() && self.state.hold_send_during_deletion() {
            self.ensure_toast_timer(cx);
            cx.notify();
            return;
        }
        // Before the budget check, which must not ask about a line that only opens the strip.
        let used_template = match self.resolve_slash_submission(&content, window, cx) {
            SlashSubmission::AsTyped => None,
            SlashSubmission::Expanded { command, text } => {
                content = text;
                Some(command)
            }
            SlashSubmission::Handled => return,
        };
        // The draft supersedes any held Regenerate / Continue / compaction / retitle command.
        self.state.pending_paid_command = None;
        let mut model = self.state.composer_model();
        // `/image <description>` sends one prompt to an image model and leaves the
        // selected chat model as it is.
        let image_prompt = shale_core::parse_slash_invocation(&content)
            .filter(|(command, _)| command == "/image")
            .map(|(_, prompt)| prompt.to_owned());
        // Checked before the budget so that confirming the budget cannot skip it.
        // `/image` goes to another model, which refuses an image itself if it takes none.
        if image_prompt.is_none() && self.state.staged_images_unsupported() {
            self.state.pending_text_only_images_confirm = true;
            cx.notify();
            return;
        }
        self.state.pending_text_only_images_confirm = false;
        let makes_image = self.state.draft_makes_image(&content);
        // The number that the composer shows for this picture. An unknown price adds nothing.
        let image_cost = makes_image
            .then(|| self.state.draft_cost_usd(&content, 0))
            .flatten()
            .unwrap_or(0.0);
        if let Some(prompt) = image_prompt {
            if prompt.is_empty() {
                self.state.push_notification(
                    NotificationLevel::Info,
                    "Describe the Image",
                    "Type what to draw after /image, for example: /image a paper boat at sunset",
                );
                cx.notify();
                return;
            }
            let Some(image_target) = self.state.composer_image_target() else {
                if self.state.stays_on_this_computer() {
                    self.state.notify_no_local_image_model();
                } else {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "No Image Model",
                        "Add a key for a provider with image models in Settings → Providers, then refresh its models.",
                    );
                }
                cx.notify();
                return;
            };
            content = prompt;
            (model.provider_id, model.provider, model.model_id) = image_target;
        }
        let is_one_off = model != self.state.window_model();
        // A first message creates the chat, which can get a preset from its folder.
        let folder_id = self.state.folder_ui.new_chat_folder;
        let new_chat = match self.state.selection_of_new_chat(folder_id) {
            _ if self.state.active_tree.is_some() => None,
            Ok(selection) => Some(selection),
            Err(reason) => {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Message Not Sent",
                    reason,
                );
                cx.notify();
                return;
            }
        };
        let from_folder = new_chat
            .as_ref()
            .filter(|chat| **chat != self.state.active_selection());
        // Checked before the budget, or the user would confirm it for a message that is refused.
        let provider_id = if let Some(chat) = from_folder {
            // A picture, or a draft written for another model, keeps the model it names.
            if !is_one_off {
                model.provider_id = chat.provider_id;
                model.provider = chat.provider;
                model.model_id.clone_from(&chat.model_id);
            }
            let card = self.state.card_for_request(
                model.provider_id,
                model.provider,
                &model.model_id,
                chat.params.local_only,
            );
            card.map_err(|err| self.ask_for_provider(format!("{}: {err}", model.model_id), cx))
                .ok()
        } else {
            self.request_provider_for(&model, cx).ok()
        };
        let Some(provider_id) = provider_id else {
            return;
        };
        model.provider_id = provider_id;
        let may_cost_money =
            !self
                .state
                .is_free_request(model.provider_id, model.provider, &model.model_id);
        if !overrides.bypass_budget
            && self
                .state
                .requires_over_budget_confirm_for(may_cost_money, image_cost)
        {
            self.state.clear_over_context_confirm();
            self.state.held_draft_cost_usd = image_cost;
            self.state.pending_over_budget_confirm = true;
            cx.notify();
            return;
        }
        self.state.pending_over_budget_confirm = false;

        let mut should_compact_first = overrides.compact_first;
        if !makes_image {
            let estimate = self.state.next_turn_estimate(&content);
            let has_branch_messages = self
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.conversation().active_leaf)
                .is_some();
            if !overrides.bypass_context
                && self.state.auto_context_mode == shale_core::AutoContextMode::Off
                && estimate.context_window_known
                && estimate.budget.is_over_budget()
            {
                self.state.pending_over_context_confirm = true;
                self.state.pending_over_context_bypass_budget = overrides.bypass_budget;
                cx.notify();
                return;
            }
            if !overrides.bypass_context
                && self.state.auto_context_mode == shale_core::AutoContextMode::AutoCompact
                && has_branch_messages
                && estimate.context_window_known
                && estimate.budget.limit_tokens > 0
            {
                let threshold = f64::from(self.state.auto_compact_threshold_pct.clamp(
                    shale_core::MIN_AUTO_COMPACT_THRESHOLD_PCT,
                    shale_core::MAX_AUTO_COMPACT_THRESHOLD_PCT,
                ));
                if estimate.budget.utilization_pct >= threshold || estimate.budget.is_over_budget()
                {
                    should_compact_first = true;
                }
            }
        }
        self.state.clear_over_context_confirm();

        if should_compact_first
            && self.state.editing_message_id.is_none()
            && !self.state.compaction_in_progress
            && !self.state.is_streaming()
            && let Some(tree) = &self.state.active_tree
            && let Some(pivot_message_id) = tree.conversation().active_leaf
        {
            let conv_id = tree.conversation().id;
            self.state.begin_compaction(conv_id);
            self.emit_command(AppCommand::CompactBranch {
                conversation_id: conv_id,
                pivot_message_id: Some(pivot_message_id),
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id.clone(),
                params: self.state.model_params.clone(),
            });
        }
        if let Some(command) = self.state.bind_conversation_for_turn() {
            self.emit_command(command);
        }
        if self.state.take_unsaved_stand_in() {
            self.persist_preferences();
        }
        if let Some(command) = used_template {
            self.record_prompt_use(command);
        }
        self.plain_text_draft = None;
        self.state.slash_menu_open = false;
        self.state.mention_menu_open = false;
        self.state.mention_trigger = None;
        self.state.mention_selected = 0;
        self.state.preview_attachment_id = None;
        self.state.context_budget_popover_open = false;
        if let Ok(mut cache) = self.composer_attachment_preview_cache.try_borrow_mut() {
            cache.clear();
        }
        let attachments = std::mem::take(&mut self.state.composer_attachments);
        self.state.composer_draft_model = None;
        self.replace_composer_text_undoably(String::new(), window, cx);
        self.focus_composer(window, cx);
        self.composer_had_draft_since_modifier_change = true;

        let use_knowledge = self.state.uses_knowledge();

        // The edit is consumed by this send, so hand the composer back to the draft it replaced.
        let editing_target = self.state.editing_message_id;
        self.cancel_edit_and_branch(window, cx);
        // Holding the key must not send that draft as well.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);

        if let Some(target_id) = editing_target
            && let Some(conv_id) = self.state.active_tree.as_mut().map(|tree| {
                let conv_id = tree.conversation().id;
                let _ = tree.edit_and_branch(target_id, content.clone(), attachments.clone());
                conv_id
            })
        {
            self.state.rebuild_active_path_cache();
            self.sync_streaming_text_view(cx);
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                s.scroll_to_end(cx);
            });
            self.emit_navigation(AppCommand::EditAndBranch {
                conversation_id: conv_id,
                target_message_id: target_id,
                new_content: content,
                attachments,
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id,
                params: self.state.model_params.clone(),
                use_knowledge,
                preset_id: self.state.active_preset_for_command(),
            });
            self.composer_edit_sent(conv_id);
            cx.notify();
            return;
        }

        // #26: Never send to a conversation that was not created when active_tree is None.
        // StartConversation creates it and sends the message in one step, so the message is not
        // held here, where quitting would lose it.
        if let Some(tree) = &self.state.active_tree {
            let conv_id = tree.conversation().id;
            self.emit_command(AppCommand::SendMessage {
                conversation_id: conv_id,
                // Resolve ordinary follow-ups against the engine's current active leaf at
                // execution time so queued CompactBranch / SwitchBranch commands take effect first.
                parent_id: None,
                content,
                attachments,
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id,
                params: self.state.model_params.clone(),
                use_knowledge,
                preset_id: self.state.active_preset_for_command(),
            });
            if is_one_off && !makes_image {
                self.rebind_after_one_off_turn();
            }
            self.composer_message_sent(conv_id, cx);
        } else if let Some(chat) = new_chat {
            let request_id = self.state.begin_create_conversation();
            let title = if self.state.auto_title_mode != shale_core::AutoTitleMode::Off {
                Some(shale_core::generate_auto_title(&content))
            } else {
                None
            };
            self.state.pending_sends.push(PendingSend {
                request_id,
                content: content.clone(),
                attachments: attachments.clone(),
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id.clone(),
                params: chat.params.clone(),
                use_knowledge,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            let conversation_id = ConversationId::new();
            self.emit_command(AppCommand::StartConversation {
                request_id: Some(request_id),
                conversation_id,
                title,
                folder_id,
                selection: Some((chat.binding(), chat.params.clone())),
                preset_id: self.state.preset_for_command(chat.preset_id),
                content,
                attachments,
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id,
                params: chat.params,
                use_knowledge,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            self.composer_message_sent(conversation_id, cx);
        }
        cx.notify();
    }

    pub(crate) fn toggle_context_budget_popover(&mut self, cx: &mut Context<Self>) {
        self.state.context_budget_popover_open = !self.state.context_budget_popover_open;
        if self.state.context_budget_popover_open {
            self.state.slash_menu_open = false;
        }
        cx.notify();
    }

    pub(crate) fn compact_active_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = &self.state.active_tree else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to compact",
                "Open a chat with messages before compacting.",
            );
            cx.notify();
            return;
        };
        let Some(pivot_message_id) = tree.conversation().active_leaf else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to compact",
                "The active branch has no messages to summarize.",
            );
            cx.notify();
            return;
        };
        let conversation_id = tree.conversation().id;
        if self.refuse_missing_preset(cx) {
            return;
        }
        // The palette and the shortcut reach this even while the compact buttons are disabled.
        if self.state.compaction_in_progress {
            let stop_hint =
                crate::actions::live_shortcut_label(cx, &crate::actions::StopGeneration);
            let message = match stop_hint {
                Some(key) => format!("This chat is already being compacted. Press {key} to stop."),
                None => "This chat is already being compacted.".to_owned(),
            };
            self.state.push_notification(
                NotificationLevel::Info,
                "Compaction in progress",
                message,
            );
            cx.notify();
            return;
        }
        if self.state.is_streaming() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Reply in progress",
                "Wait for the reply to finish or stop it, then compact.",
            );
            cx.notify();
            return;
        }
        let Ok(provider_id) = self.chat_request_provider(cx) else {
            return;
        };
        let command = AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id: Some(pivot_message_id),
            provider_id,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
            params: self.state.model_params.clone(),
        };
        self.request_paid_command(
            PaidAction::CompactBranch,
            conversation_id,
            command,
            window,
            cx,
        );
    }

    pub(crate) fn regenerate_active_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = &self.state.active_tree else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to rename",
                "Open a chat before regenerating its title.",
            );
            cx.notify();
            return;
        };
        let conversation_id = tree.conversation().id;
        if self.refuse_missing_preset(cx) {
            return;
        }
        let Ok(provider_id) = self.chat_request_provider(cx) else {
            return;
        };
        let command = AppCommand::RegenerateTitle {
            conversation_id,
            provider_id,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
            local_only: self.state.model_params.local_only,
        };
        self.request_paid_command(
            PaidAction::RegenerateTitle,
            conversation_id,
            command,
            window,
            cx,
        );
    }

    /// Whether [`Self::stop_generation`] has a response, a paused tool call or a compaction to cancel.
    pub(crate) fn can_stop_generation(&self) -> bool {
        if self.state.quick_ask_open {
            return self.state.quick_ask.is_streaming
                || self.state.quick_ask.active_request_id.is_some();
        }
        match self.state.mode {
            AppMode::Chat => {
                self.state.is_streaming()
                    || self.state.first_pending_tool_call().is_some()
                    || self.state.compaction_in_progress
            }
            AppMode::Arena => self.state.is_arena_streaming(),
            AppMode::Settings => false,
        }
    }

    pub(crate) fn stop_generation(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.cancel_quick_ask(cx);
            cx.notify();
            return;
        }
        match self.state.mode {
            AppMode::Chat => {
                if let Some(tree) = &self.state.active_tree {
                    let conv_id = tree.conversation().id;
                    let msg_id = self.state.streaming_message_id();
                    for msg in tree.all_messages() {
                        for tc in &msg.tool_calls {
                            if tc.approval == shale_core::ToolApprovalState::Pending {
                                self.state.staged_always_allow.remove(&tc.id);
                            }
                        }
                    }
                    self.emit_command(AppCommand::StopGeneration {
                        conversation_id: conv_id,
                        message_id: msg_id,
                    });
                }
            }
            AppMode::Arena => {
                if let Some(session_id) = self.streaming_arena_session_id() {
                    self.emit_command(AppCommand::StopArena { session_id });
                }
            }
            AppMode::Settings => {}
        }
        cx.notify();
    }

    pub(crate) fn switch_branch(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        delta: isize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let prev_effective = self.state.effective_inspected_message_id();
        let switched = self.state.active_tree.as_mut().is_some_and(|tree| {
            tree.conversation().id == conversation_id
                && tree.switch_sibling(message_id, delta).is_ok()
        });
        if switched {
            // The message in question may not be on the branch shown now.
            self.state.pending_delete_message_id = None;
            self.state.rebuild_active_path_cache();
            self.sync_streaming_text_view(cx);
            if self.state.effective_inspected_message_id() != prev_effective {
                self.state.inspected_request_round = 0;
                self.state.inspected_request_copied_id = None;
                self.maybe_load_inspected_request(window, cx);
            }
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
        }
        self.emit_navigation(AppCommand::SwitchBranch {
            conversation_id,
            message_id,
            delta,
        });
        cx.notify();
    }

    /// Emits the deletion the user just confirmed. The row stays until the engine answers with
    /// `CoreEvent::MessageDeleted`, because it refuses while the subtree is streaming.
    /// Edits and "Continue" in the conversation are held back until then.
    pub(crate) fn confirm_delete_message(&mut self, cx: &mut Context<Self>) {
        if let Some(message_id) = self.state.pending_delete_message_id.take()
            && let Some(tree) = self.state.active_tree.as_ref()
            && tree.get(message_id).is_some()
        {
            let conversation_id = tree.conversation().id;
            if self
                .state
                .deleting_messages
                .insert((conversation_id, message_id))
            {
                self.emit_command(AppCommand::DeleteMessage {
                    conversation_id,
                    message_id,
                });
            }
        }
        cx.notify();
    }

    pub(crate) fn select_branch_node(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let prev_effective = self.state.effective_inspected_message_id();
        let switched = self.state.active_tree.as_mut().is_some_and(|tree| {
            tree.conversation().id == conversation_id && tree.switch_to_branch(message_id).is_ok()
        });
        if switched {
            // The message in question may not be on the branch shown now.
            self.state.pending_delete_message_id = None;
            self.state.rebuild_active_path_cache();
            self.sync_streaming_text_view(cx);
            if self.state.effective_inspected_message_id() != prev_effective {
                self.state.inspected_request_round = 0;
                self.state.inspected_request_copied_id = None;
                self.maybe_load_inspected_request(window, cx);
            }
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
        }
        self.emit_navigation(AppCommand::SelectBranchNode {
            conversation_id,
            message_id,
        });
        cx.notify();
    }

    /// Returns `true` when focus is in a text input where chat shortcuts should not fire:
    /// any input other than the composer, or the composer while it holds text.
    /// An empty composer holds focus by default in Chat, so shortcuts stay usable there.
    pub(crate) fn is_typing_in_input(&self, window: &Window, cx: &App) -> bool {
        let composer_focused = self
            .composer_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        if composer_focused {
            !self.composer_input.read(cx).value().is_empty()
        } else {
            window
                .context_stack()
                .iter()
                .any(|context| context.contains("Input"))
        }
    }

    /// Returns the last assistant message on the active path, if any.
    pub(crate) fn last_assistant_message_id(&self) -> Option<MessageId> {
        self.state
            .active_messages()
            .into_iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map(|m| m.id)
    }

    /// Returns the last non-empty assistant message on the active path that can be copied.
    pub(crate) fn last_copyable_assistant_message_id(&self) -> Option<MessageId> {
        self.state
            .active_messages()
            .into_iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.id)
    }

    /// Returns `true` when chat-level shortcuts may act on the active chat.
    pub(crate) fn chat_shortcuts_enabled(&self) -> bool {
        self.state.mode == AppMode::Chat
            && !self.state.standalone_quick_ask
            && !self.has_modal_overlay_open()
    }

    /// Returns `true` when Arena-level shortcuts may act on the active Arena session.
    pub(crate) fn arena_shortcuts_enabled(&self) -> bool {
        self.state.mode == AppMode::Arena
            && !self.state.standalone_quick_ask
            && !self.has_modal_overlay_open()
    }

    /// Returns the last fenced code block from the newest assistant message on the active path
    /// that contains one.
    pub(crate) fn last_assistant_code_block(&self) -> Option<String> {
        self.state
            .active_messages()
            .into_iter()
            .rev()
            .filter(|m| m.role == Role::Assistant && !m.content.is_empty())
            .find_map(|m| last_fenced_code_block(&m.content, m.status == MessageStatus::Complete))
    }

    /// Regenerates `msg_id` in `conversation_id`, checking presets, target model, and budget.
    pub(crate) fn regenerate_message(
        &mut self,
        conversation_id: ConversationId,
        msg_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_missing_preset(cx) {
            return;
        }
        let use_knowledge = self.state.uses_knowledge();
        let Some(target) = self
            .state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(msg_id))
            .map(|m| self.state.regenerate_target(m))
        else {
            return;
        };
        let Some((provider_id, provider, model_id)) = target else {
            self.state.notify_no_local_image_model();
            cx.notify();
            return;
        };
        let model = ModelSelection {
            provider_id,
            provider,
            model_id: model_id.clone(),
        };
        let Ok(provider_id) = self.begin_turn(&model, cx) else {
            return;
        };
        let command = AppCommand::Regenerate {
            conversation_id,
            assistant_message_id: msg_id,
            provider_id,
            provider,
            model_id,
            params: self.state.model_params.clone(),
            use_knowledge,
            preset_id: self.state.active_preset_for_command(),
        };
        self.request_paid_command(PaidAction::Regenerate, conversation_id, command, window, cx);
    }

    /// Regenerates the last assistant reply on the active path unless generation is in progress.
    pub(crate) fn regenerate_last_response(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        if self.state.is_streaming() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Reply in progress",
                "Wait for the reply to finish or stop it, then regenerate.",
            );
            cx.notify();
            return;
        }
        let Some(msg_id) = self.last_assistant_message_id() else {
            return;
        };
        self.regenerate_message(conversation_id, msg_id, window, cx);
    }

    /// Copies the Markdown of the last non-empty assistant reply on the active path.
    pub(crate) fn copy_last_response(&mut self, cx: &mut Context<Self>) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(msg_id) = self.last_copyable_assistant_message_id() else {
            return;
        };
        self.copy_message_markdown(msg_id, cx);
    }

    /// Copies the last fenced code block from the active path's assistant replies.
    pub(crate) fn copy_last_code_block(&mut self, cx: &mut Context<Self>) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(code) = self.last_assistant_code_block() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(code));
        self.state.announce("Copied code block");
        cx.notify();
    }

    /// Steps the last branched message on the active path to its previous (`-1`) or next (`1`) sibling.
    pub(crate) fn switch_last_sibling_branch(
        &mut self,
        delta: isize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        let Some(node) = self.state.last_branched_node() else {
            return;
        };
        let target_id = match delta.cmp(&0) {
            std::cmp::Ordering::Less => node.prev_sibling_id,
            std::cmp::Ordering::Greater => node.next_sibling_id,
            std::cmp::Ordering::Equal => return,
        };
        let Some(target_id) = target_id else {
            return;
        };
        self.switch_branch(conversation_id, node.message_id, delta, window, cx);
        if let Some(updated) = self
            .state
            .active_row_index(target_id)
            .and_then(|row| self.state.active_path_node(row))
        {
            self.state.announce(format!(
                "Branch {} of {}",
                updated.sibling_index + 1,
                updated.sibling_count
            ));
        }
    }

    /// Renames the focused sidebar folder or chat when sidebar rows have keyboard focus, or falls
    /// back to renaming the active chat.
    pub(crate) fn rename_focused_sidebar_or_active_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        if self.try_rename_focused_sidebar_target(window, cx) {
            return;
        }
        self.begin_rename_active_conversation(window, cx);
    }

    /// Expands the sidebar if needed and opens inline rename for the active conversation.
    pub(crate) fn begin_rename_active_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        let Some(folder_id) = self
            .state
            .conversations
            .iter()
            .find(|c| c.id == conversation_id)
            .map(|c| c.folder_id)
        else {
            return;
        };
        self.state.sidebar_collapsed = false;
        if let Some(folder_id) = folder_id {
            self.state.collapsed_folders.remove(&folder_id);
        }
        if !self.state.sidebar_search_query.is_empty()
            && !self.state.sidebar_display_rows().iter().any(|row| {
                matches!(
                    row,
                    SidebarDisplayRow::Conversation {
                        conversation_id: id,
                        ..
                    } if *id == conversation_id
                )
            })
        {
            self.sidebar_search_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.state.set_sidebar_search_query(String::new());
        }
        let target = SidebarFocusTarget::Conversation(conversation_id);
        self.state.sidebar_focus = Some(target);
        self.state.bump_sidebar_generation();
        self.reveal_sidebar_focus(cx);
        self.begin_sidebar_rename(target, window, cx);
    }

    /// Opens the delete confirmation dialog for the active conversation.
    pub(crate) fn request_delete_active_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        self.request_delete_conversation(conversation_id, window, cx);
    }

    /// Archives the active chat, or restores it if already archived.
    pub(crate) fn toggle_archive_active_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(conv_id) = self.state.active_conversation_id() else {
            return;
        };
        let is_archived = self
            .state
            .conversations
            .iter()
            .find(|c| c.id == conv_id)
            .map(|c| c.archived)
            .or_else(|| {
                self.state
                    .active_tree
                    .as_ref()
                    .filter(|t| t.conversation().id == conv_id)
                    .map(|t| t.conversation().archived)
            })
            .unwrap_or(false);
        let next_archived = !is_archived;
        if let Some(c) = self
            .state
            .conversations
            .iter_mut()
            .find(|c| c.id == conv_id)
        {
            c.archived = next_archived;
        }
        if let Some(t) = &mut self.state.active_tree
            && t.conversation().id == conv_id
        {
            t.conversation_mut().archived = next_archived;
        }
        if self.state.active_thread_menu_id == Some(conv_id)
            || self.state.tagging_conversation_id == Some(conv_id)
        {
            self.close_sidebar_tray(window, cx);
        }
        self.state.bump_sidebar_generation();
        self.emit_command(AppCommand::ArchiveConversation {
            conversation_id: conv_id,
            archived: next_archived,
        });
        self.state.announce(if next_archived {
            "Archived chat"
        } else {
            "Unarchived chat"
        });
        cx.notify();
    }

    /// Toggles showing archived chats in the sidebar and expands the sidebar when enabling it.
    pub(crate) fn toggle_archived_filter(&mut self, cx: &mut Context<Self>) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        self.state.toggle_show_archived();
        if self.state.show_archived && self.state.sidebar_collapsed {
            self.state.sidebar_collapsed = false;
            self.persist_preferences();
        }
        self.state.announce(if self.state.show_archived {
            "Showing archived chats"
        } else {
            "Hiding archived chats"
        });
        cx.notify();
    }

    /// Expands the sidebar if needed and opens the inline tag editor for the active chat.
    pub(crate) fn begin_tag_active_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        let Some((folder_id, is_archived)) = self
            .state
            .conversations
            .iter()
            .find(|c| c.id == conversation_id)
            .map(|c| (c.folder_id, c.archived))
        else {
            return;
        };
        if self.state.sidebar_collapsed {
            self.state.sidebar_collapsed = false;
            self.persist_preferences();
        }
        if is_archived && !self.state.show_archived {
            self.state.show_archived = true;
        }
        // Expand every ancestor folder so nested chats become visible before focusing the input.
        let mut cursor = folder_id;
        let mut hops = 0usize;
        while let Some(fid) = cursor {
            if hops > self.state.folders.len() {
                break;
            }
            hops += 1;
            self.state.collapsed_folders.remove(&fid);
            cursor = self
                .state
                .folders
                .iter()
                .find(|f| f.id == fid)
                .and_then(|f| f.parent_id);
        }
        self.state.bump_sidebar_generation();
        let row_visible = self.state.sidebar_display_rows().iter().any(|row| {
            matches!(
                row,
                SidebarDisplayRow::Conversation {
                    conversation_id: id,
                    ..
                } if *id == conversation_id
            )
        });
        if !row_visible {
            if !self.state.sidebar_search_query.is_empty() {
                self.sidebar_search_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.state.set_sidebar_search_query(String::new());
            }
            if self.state.active_tag_filter.is_some() {
                self.state.set_active_tag_filter(None);
            }
        }
        self.state.renaming_folder_id = None;
        self.state.renaming_conversation_id = None;
        self.state.active_thread_menu_id = Some(conversation_id);
        self.state.tagging_conversation_id = Some(conversation_id);
        self.state.sidebar_focus = Some(SidebarFocusTarget::Conversation(conversation_id));
        self.state.bump_sidebar_generation();
        self.reveal_sidebar_focus(cx);
        let input = self.ensure_tag_input(window, cx);
        input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Selects all visible sidebar chats for bulk actions and focuses the sidebar list.
    pub(crate) fn select_all_visible_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        if !self.state.has_visible_sidebar_conversations() {
            return;
        }
        if self.state.sidebar_collapsed {
            self.state.sidebar_collapsed = false;
            self.persist_preferences();
        }
        self.state.select_all_visible_conversations();
        self.sidebar_list_focus.focus(window, cx);
        let count = self.state.selected_conversation_ids.len();
        self.state.announce(format!(
            "{} selected",
            crate::theme::count_label(count as u64, "chat", "chats")
        ));
        cx.notify();
    }
}
