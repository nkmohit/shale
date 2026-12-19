//! Chat/Arena submission, cancellation, branch switching, compaction, and MCP tool approval actions.

use gpui_kit::{Context, Window};
use shale_core::{
    AppCommand, ArenaTarget, ConversationId, MessageId, NotificationLevel, ToolApprovalState,
    ToolCallId,
};

use crate::state::{AppMode, PendingSend};

use super::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn emit_command(&self, command: AppCommand) {
        (self.on_command)(command);
    }

    pub(crate) fn create_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_quick_ask_state(cx);
        self.active_prompt_vars = None;
        self.state.mode = AppMode::Chat;
        self.state.active_tree = None;
        self.state.invalidate_active_path_cache();
        self.state.editing_message_id = None;
        self.state.highlighted_message_id = None;
        self.state.pending_send = None;
        self.state.awaiting_new_conversation = true;
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
        self.emit_command(AppCommand::CreateConversation {
            title: None,
            folder_id: None,
            preset_id: self.state.active_preset_id,
        });
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_composer_inner(false, window, cx);
    }

    pub(crate) fn confirm_over_budget_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.pending_over_budget_confirm = false;
        self.submit_composer_inner(true, window, cx);
    }

    pub(super) fn submit_composer_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = self.composer_input.read(cx).value().trim().to_owned();
        if content.is_empty() && self.state.composer_attachments.is_empty() {
            return;
        }
        if !bypass_budget_confirm
            && self.state.confirm_over_budget_send
            && !self.state.active_provider.is_local()
            && self.state.monthly_spend_status() == shale_core::SpendStatus::HardLimitReached
        {
            self.state.pending_over_budget_confirm = true;
            cx.notify();
            return;
        }
        self.state.pending_over_budget_confirm = false;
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
        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));

        let use_knowledge = self.state.knowledge_rag_enabled
            && self.state.knowledge_folders.iter().any(|f| f.enabled);

        if let Some(target_id) = self.state.editing_message_id.take()
            && let Some(conv_id) = self.state.active_tree.as_mut().map(|tree| {
                let conv_id = tree.conversation().id;
                let _ = tree.edit_and_branch(target_id, content.clone(), attachments.clone());
                conv_id
            })
        {
            self.state.rebuild_active_path_cache();
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                s.scroll_to_end(cx);
            });
            self.emit_command(AppCommand::EditAndBranch {
                conversation_id: conv_id,
                target_message_id: target_id,
                new_content: content,
                attachments,
                provider_id: self.state.active_provider_id,
                provider: self.state.active_provider,
                model_id: self.state.active_model_id.clone(),
                params: self.state.model_params.clone(),
                use_knowledge,
            });
            cx.notify();
            return;
        }

        // #26: Never invent an unpersisted phantom ConversationId when active_tree is None.
        // Emit CreateConversation first and flush the queued SendMessage once ConversationLoaded arrives.
        if let Some(tree) = &self.state.active_tree {
            let conv_id = tree.conversation().id;
            let parent_id = tree.conversation().active_leaf;
            self.emit_command(AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id,
                content,
                attachments,
                provider_id: self.state.active_provider_id,
                provider: self.state.active_provider,
                model_id: self.state.active_model_id.clone(),
                params: self.state.model_params.clone(),
                use_knowledge,
            });
        } else {
            let title = if self.state.auto_title_mode != shale_core::AutoTitleMode::Off {
                Some(shale_core::generate_auto_title(&content))
            } else {
                None
            };
            self.state.pending_send = Some(PendingSend {
                content,
                attachments,
                provider_id: self.state.active_provider_id,
                provider: self.state.active_provider,
                model_id: self.state.active_model_id.clone(),
                params: self.state.model_params.clone(),
                use_knowledge,
            });
            self.emit_command(AppCommand::CreateConversation {
                title,
                folder_id: None,
                preset_id: self.state.active_preset_id,
            });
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

    pub(crate) fn compact_active_branch(&mut self, cx: &mut Context<Self>) {
        let Some(tree) = &self.state.active_tree else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to Compact",
                "Open a conversation with messages before compacting.",
            );
            cx.notify();
            return;
        };
        let Some(pivot_message_id) = tree.conversation().active_leaf else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to Compact",
                "The active branch has no messages to summarize.",
            );
            cx.notify();
            return;
        };
        let conversation_id = tree.conversation().id;
        self.state.begin_compaction(conversation_id);
        self.state.context_budget_popover_open = false;
        self.emit_command(AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id: Some(pivot_message_id),
            provider_id: self.state.active_provider_id,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
            params: self.state.model_params.clone(),
        });
        cx.notify();
    }

    pub(crate) fn regenerate_active_title(&mut self, cx: &mut Context<Self>) {
        let Some(tree) = &self.state.active_tree else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to Title",
                "Open a conversation before regenerating its title.",
            );
            cx.notify();
            return;
        };
        let conversation_id = tree.conversation().id;
        self.emit_command(AppCommand::RegenerateTitle {
            conversation_id,
            provider_id: self.state.active_provider_id,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
        });
        cx.notify();
    }

    pub(crate) fn submit_arena(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_arena_inner(false, window, cx);
    }

    pub(crate) fn confirm_over_budget_arena_send(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_arena_over_budget_confirm = false;
        self.submit_arena_inner(true, window, cx);
    }

    pub(super) fn submit_arena_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = self.arena_composer_input.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let targets: Vec<ArenaTarget> = self.state.resolved_arena_targets();
        if targets.is_empty() {
            return;
        }
        let has_remote_target = targets.iter().any(|t| !t.provider_kind.is_local());
        if !bypass_budget_confirm
            && self.state.confirm_over_budget_send
            && has_remote_target
            && self.state.monthly_spend_status() == shale_core::SpendStatus::HardLimitReached
        {
            self.state.pending_arena_over_budget_confirm = true;
            cx.notify();
            return;
        }
        self.state.pending_arena_over_budget_confirm = false;
        self.arena_composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.state.arena_slots = targets.clone();

        self.emit_command(AppCommand::RunArena { prompt, targets });
        cx.notify();
    }

    /// Returns the active Arena session ID if any of its columns are pending or streaming.
    pub(crate) fn streaming_arena_session_id(&self) -> Option<shale_core::ArenaSessionId> {
        self.state.arena_session.as_ref().and_then(|session| {
            session
                .columns
                .iter()
                .any(|col| col.status.is_in_progress())
                .then_some(session.id)
        })
    }

    pub(crate) fn stop_arena(&mut self, cx: &mut Context<Self>) {
        if let Some(session_id) = self.streaming_arena_session_id() {
            self.emit_command(AppCommand::StopArena { session_id });
        }
        cx.notify();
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
        cx: &mut Context<Self>,
    ) {
        let switched = self.state.active_tree.as_mut().is_some_and(|tree| {
            tree.conversation().id == conversation_id
                && tree.switch_sibling(message_id, delta).is_ok()
        });
        if switched {
            self.state.rebuild_active_path_cache();
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
        }
        self.emit_command(AppCommand::SwitchBranch {
            conversation_id,
            message_id,
            delta,
        });
        cx.notify();
    }

    pub(crate) fn select_branch_node(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) {
        let switched = self.state.active_tree.as_mut().is_some_and(|tree| {
            tree.conversation().id == conversation_id && tree.switch_to_branch(message_id).is_ok()
        });
        if switched {
            self.state.rebuild_active_path_cache();
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
        }
        self.emit_command(AppCommand::SelectBranchNode {
            conversation_id,
            message_id,
        });
        cx.notify();
    }

    pub(crate) fn approve_tool_call(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        cx: &mut Context<Self>,
    ) {
        let mut updated = false;
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
        {
            tc.approval = ToolApprovalState::Approved;
            updated = true;
        }
        if updated {
            self.state.invalidate_active_path_cache();
        }
        self.emit_command(AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id,
        });
        cx.notify();
    }

    pub(crate) fn deny_tool_call(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let mut updated = false;
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
        {
            tc.approval = ToolApprovalState::Denied {
                reason: reason.clone(),
            };
            updated = true;
        }
        if updated {
            self.state.invalidate_active_path_cache();
        }
        self.emit_command(AppCommand::DenyToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            reason,
        });
        cx.notify();
    }

    pub(crate) fn approve_first_pending_tool_call(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.state.has_active_pending_approval() {
            return false;
        }
        let Some((conv_id, msg_id, tc_id)) = self.state.first_pending_tool_call() else {
            return false;
        };
        self.approve_tool_call(conv_id, msg_id, tc_id, cx);
        true
    }

    pub(crate) fn deny_first_pending_tool_call(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.state.has_active_pending_approval() {
            return false;
        }
        let Some((conv_id, msg_id, tc_id)) = self.state.first_pending_tool_call() else {
            return false;
        };
        self.deny_tool_call(conv_id, msg_id, tc_id, "Denied by user".into(), cx);
        true
    }
}
