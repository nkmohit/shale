//! Answers to tool calls that wait for approval, and the tools that are always allowed.

use gpui_kit::{
    Action, App, Context, Focusable, KeyUpEvent, Keystroke, ModifiersChangedEvent, Window,
};
use shale_core::mcp::{parse_scoped_tool_key, scoped_tool_key};
use shale_core::{AppCommand, ConversationId, MessageId, ToolApprovalState, ToolCallId};

use super::approval_keys::{ApprovalKeyGuard, platform_reports_repeat};
use crate::actions::{ApprovePendingTool, DenyPendingTool};

use super::{ShaleRootView, answer_guard};

impl ShaleRootView {
    /// Asks the engine to always allow one MCP tool, for exactly the definition
    /// that the user was looking at.
    ///
    /// The UI shows the grant only once the engine reports it. The engine refuses
    /// it if the tool is gone or no longer matches `shown_definition`.
    pub(crate) fn grant_tool_always_allow(
        &mut self,
        server_id: &str,
        tool_name: &str,
        shown_definition: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        self.emit_command(AppCommand::SetToolAlwaysAllow {
            server_id: server_id.to_owned(),
            tool_name: tool_name.to_owned(),
            allowed: true,
            shown_definition: Some(shown_definition),
        });
        cx.notify();
    }

    /// Makes one tool ask before every call again.
    pub(crate) fn revoke_tool_always_allow(
        &mut self,
        server_id: &str,
        tool_name: &str,
        cx: &mut Context<Self>,
    ) {
        self.state
            .always_allow_tools
            .remove(&scoped_tool_key(server_id, tool_name));
        self.emit_command(AppCommand::SetToolAlwaysAllow {
            server_id: server_id.to_owned(),
            tool_name: tool_name.to_owned(),
            allowed: false,
            shown_definition: None,
        });
        cx.notify();
    }

    /// Revokes every `Always allow` grant of one MCP server.
    pub(crate) fn revoke_server_always_allow(&mut self, server_id: &str, cx: &mut Context<Self>) {
        self.state.always_allow_tools.retain(|key| {
            parse_scoped_tool_key(key).is_some_and(|(granted_id, _)| granted_id != server_id)
        });
        self.emit_command(AppCommand::RevokeServerAlwaysAllow {
            server_id: server_id.to_owned(),
        });
        cx.notify();
    }

    /// Stages an `Always allow` grant for one pending tool call until the user approves it.
    ///
    /// Does not modify [`crate::state::UiState::always_allow_tools`] or emit a command;
    /// denying, stopping, or closing the call drops the staged choice.
    pub(crate) fn stage_tool_always_allow(
        &mut self,
        tool_call_id: ToolCallId,
        shown_definition: Option<serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        self.state
            .staged_always_allow
            .insert(tool_call_id, shown_definition);
        cx.notify();
    }

    /// Clears a staged `Always allow` choice for one pending tool call, and if the tool
    /// already has an active grant (for example while suspended beside outside text),
    /// revokes that grant right away.
    pub(crate) fn unstage_or_revoke_tool_always_allow(
        &mut self,
        tool_call_id: ToolCallId,
        server_id: &str,
        tool_name: &str,
        cx: &mut Context<Self>,
    ) {
        let cleared = self
            .state
            .staged_always_allow
            .remove(&tool_call_id)
            .is_some();
        let has_active_grant = self
            .state
            .always_allow_tools
            .contains(&scoped_tool_key(server_id, tool_name));
        if has_active_grant {
            self.revoke_tool_always_allow(server_id, tool_name, cx);
        } else if cleared {
            cx.notify();
        }
    }

    fn approve_tool_call_inner(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
    ) -> bool {
        let mut updated = false;
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && msg.status.is_in_progress()
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
            && tc.approval == ToolApprovalState::Pending
        {
            tc.approval = ToolApprovalState::Approved;
            updated = true;
        }
        if !updated {
            self.state.staged_always_allow.remove(&tool_call_id);
            return false;
        }
        let staged = self.state.staged_always_allow.remove(&tool_call_id);
        let always_allow = staged.is_some();
        let shown_definition = staged.flatten();
        self.emit_command(AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            always_allow,
            shown_definition,
        });
        true
    }

    fn deny_tool_call_inner(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        reason: String,
    ) -> bool {
        self.state.staged_always_allow.remove(&tool_call_id);
        let mut updated = false;
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && msg.status.is_in_progress()
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
            && tc.approval == ToolApprovalState::Pending
        {
            tc.approval = ToolApprovalState::Denied {
                reason: reason.clone(),
            };
            updated = true;
        }
        if !updated {
            return false;
        }
        self.emit_command(AppCommand::DenyToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            reason,
        });
        true
    }

    fn pending_tool_call_ids(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Vec<ToolCallId> {
        let Some(tree) = &self.state.active_tree else {
            return Vec::new();
        };
        if tree.conversation().id != conversation_id {
            return Vec::new();
        }
        let Some(msg) = tree.get(message_id) else {
            return Vec::new();
        };
        if !msg.status.is_in_progress() {
            return Vec::new();
        }
        msg.tool_calls
            .iter()
            .filter(|tc| tc.approval == ToolApprovalState::Pending)
            .map(|tc| tc.id)
            .collect()
    }

    pub(crate) fn approve_tool_call(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        cx: &mut Context<Self>,
    ) {
        if self.approve_tool_call_inner(conversation_id, message_id, tool_call_id) {
            self.state.invalidate_active_path_cache();
        }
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
        if self.deny_tool_call_inner(conversation_id, message_id, tool_call_id, reason) {
            self.state.invalidate_active_path_cache();
        }
        cx.notify();
    }

    /// Approves every still-pending tool call on `message_id`, emitting one
    /// per-call [`AppCommand::ApproveToolCall`] so each call keeps its own
    /// staged `Always allow` setting and schema-drift check.
    pub(crate) fn approve_all_pending_tool_calls(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) {
        let pending_ids = self.pending_tool_call_ids(conversation_id, message_id);
        if pending_ids.is_empty() {
            return;
        }
        let mut updated = false;
        for tc_id in pending_ids {
            updated |= self.approve_tool_call_inner(conversation_id, message_id, tc_id);
        }
        if updated {
            self.state.invalidate_active_path_cache();
        }
        cx.notify();
    }

    /// Denies every still-pending tool call on `message_id`, dropping any
    /// staged `Always allow` choice on each denied call.
    pub(crate) fn deny_all_pending_tool_calls(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let pending_ids = self.pending_tool_call_ids(conversation_id, message_id);
        if pending_ids.is_empty() {
            return;
        }
        let mut updated = false;
        for tc_id in pending_ids {
            updated |=
                self.deny_tool_call_inner(conversation_id, message_id, tc_id, reason.clone());
        }
        if updated {
            self.state.invalidate_active_path_cache();
        }
        cx.notify();
    }

    /// Returns `true` when the composer holds something the user is preparing to send: text,
    /// attachments, a URL that is still being fetched, a prompt template whose fields are being
    /// filled in, or a send held back by the budget check.
    pub(crate) fn composer_holds_draft(&self, cx: &App) -> bool {
        !self.composer_input.read(cx).value().is_empty()
            || !self.state.composer_attachments.is_empty()
            || !self.state.pending_url_fetches.is_empty()
            || self.active_prompt_vars.is_some()
            || self.state.pending_over_budget_confirm
            || self.state.pending_over_context_confirm
            || self.state.pending_text_only_images_confirm
            || self.state.active_pending_paid_command().is_some()
    }

    /// Decides whether the approve/deny shortcuts may answer the pending tool call. They share
    /// their keys with text editing and sending, so a focused text input keeps them. The one
    /// exception is an empty composer, which has nothing to edit or send and holds focus by
    /// default. The composer's buttons, chips and menus follow the composer's rule.
    ///
    /// A composer that was emptied while the modifier key is still down does not count yet.
    /// Otherwise holding or repeating Ctrl+Backspace to clear a draft would go on to deny the
    /// tool call, and repeating Cmd/Ctrl+Enter after a send would approve it.
    ///
    /// A draft also blocks the shortcuts while focus is outside the composer: the user may mean
    /// to send it, and an approval cannot be taken back.
    fn approval_shortcut_applies(&self, window: &Window, cx: &App) -> bool {
        self.approval_shortcut_allowed_by_focus(window, cx)
            && !(self.composer_had_draft_since_modifier_change
                && self.is_composer_area_focused(window))
    }

    pub(super) fn is_composer_area_focused(&self, window: &Window) -> bool {
        window
            .context_stack()
            .iter()
            .any(|context| context.contains("ShaleComposerArea"))
    }

    fn approval_shortcut_allowed_by_focus(&self, window: &Window, cx: &App) -> bool {
        if self.composer_holds_draft(cx) {
            return false;
        }
        let composer_focus = self.composer_input.read(cx).focus_handle(cx);
        composer_focus.is_focused(window)
            || !window
                .context_stack()
                .iter()
                .any(|context| context.contains("Input"))
    }

    /// Records a key press for the [`ApprovalKeyGuard`], whatever that press goes on to do.
    pub(super) fn track_approval_key_press(&self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        let with_modifier = keystroke.modifiers.secondary(cx);
        let platform_repeat = platform_reports_repeat(cx);
        ApprovalKeyGuard::update(cx, |guard| {
            guard.press(keystroke, with_modifier, platform_repeat);
        });
        if ApprovalKeyGuard::current(cx).press_is_swallowed() {
            cx.stop_propagation();
        }
    }

    pub(super) fn handle_capture_key_up(
        &mut self,
        event: &KeyUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        ApprovalKeyGuard::update(cx, |guard| guard.release(&event.keystroke));
        cx.default_global::<answer_guard::ActivationKeys>()
            .release(&event.keystroke.key);
    }

    pub(super) fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Other modifiers may change while the shortcut modifier stays down.
        let modifier_down = event.modifiers.secondary(cx);
        // On macOS, GPUI drops the release of a modifier that was pressed in another window. The
        // next press then shows that there was a release: `⌘` is down alone, and this window last
        // saw it up.
        let missed_release = cfg!(target_os = "macos")
            && modifier_down
            && !self.shortcut_modifier_seen_down
            && event.modifiers.number_of_modifiers() == 1;
        self.shortcut_modifier_seen_down = modifier_down;
        ApprovalKeyGuard::update(cx, |guard| {
            if missed_release {
                guard.set_modifier(false);
            }
            guard.set_modifier(modifier_down);
        });
        self.composer_had_draft_since_modifier_change = self.composer_holds_draft(cx);
        if self.state.has_active_pending_approval() {
            cx.notify();
        }
    }

    /// Returns `true` when the approve or deny key that is being handled may answer the pending
    /// tool call. Otherwise the key goes on to its usual command.
    pub(super) fn approval_key_answers(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !ApprovalKeyGuard::current(cx).press_is_repeat()
            && self.approval_shortcut_applies(window, cx)
        {
            return true;
        }
        // The composer may consume this key and end up empty without a text change event, for
        // example when it runs a slash command.
        self.composer_had_draft_since_modifier_change |= self.composer_holds_draft(cx);
        cx.propagate();
        false
    }

    /// Returns `true` when pressing the approve and deny shortcuts now would answer the pending
    /// tool call: both keys resolve to Shale's actions, and the handlers would accept them.
    fn approval_shortcuts_answer_pending_call(&self, window: &Window, cx: &App) -> bool {
        if !self.state.has_active_pending_approval()
            || !self.approval_shortcut_allowed_by_focus(window, cx)
            || self.elicitation_just_ended(window)
        {
            return false;
        }
        // With no modifier held, the shortcut starts with a modifier press, which resets the
        // draft flag. Only a modifier that is already down keeps the keys blocked by it.
        let modifier_down = window.modifiers().modified();
        if !ApprovalKeyGuard::current(cx).next_press_can_answer(modifier_down)
            || (modifier_down && !self.approval_shortcut_applies(window, cx))
        {
            return false;
        }
        let context_stack = window.context_stack();
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let resolves_to = |action: &dyn Action| {
            keymap.bindings_for_action(action).any(|binding| {
                let raw = binding.keystrokes();
                if let [single] = raw {
                    let ks = [single.inner().clone()];
                    keymap
                        .bindings_for_input(&ks, &context_stack)
                        .0
                        .first()
                        .is_some_and(|resolved| resolved.action().partial_eq(action))
                } else {
                    let keystrokes: Vec<Keystroke> =
                        raw.iter().map(|k| k.inner().clone()).collect();
                    keymap
                        .bindings_for_input(&keystrokes, &context_stack)
                        .0
                        .first()
                        .is_some_and(|resolved| resolved.action().partial_eq(action))
                }
            })
        };
        resolves_to(&ApprovePendingTool) && resolves_to(&DenyPendingTool)
    }

    /// Updates the approval card's shortcut hints once the current frame is drawn. The keys
    /// depend on which element has focus, and an element that this frame adds, such as a find bar
    /// that just opened, is not in the focus tree while the frame is still rendering.
    pub(super) fn schedule_approval_hint_sync(&self, window: &Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |this, window, cx| {
            let visible = this.approval_shortcuts_answer_pending_call(window, cx);
            if this.approval_hints_visible != visible {
                this.approval_hints_visible = visible;
                cx.notify();
            }
        });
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
