//! Arena: send, stop, retry and continue columns, and scroll them together.

use std::time::Duration;

use gpui_kit::{ClipboardItem, Context, Window, point, px};
use shale_core::{
    AppCommand, ArenaSessionId, ArenaTarget, MessageId, NotificationLevel, ProviderChoiceError,
    ProviderId,
};

use crate::provider_routing::NOTHING_SENT;
use crate::state::AppMode;

use super::{PromotedAnswer, ShaleRootView};

/// Duration an Arena column's copy button stays in its "Copied" state before resetting.
const ARENA_COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

impl ShaleRootView {
    /// Puts an Arena prompt that the engine did not send back into its composer, in front of what
    /// was typed since.
    pub(super) fn restore_returned_arena_prompt(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_arena_composer_input(window, cx);
        input.update(cx, |input, cx| {
            let typed = input.value();
            let text = if typed.trim().is_empty() {
                prompt
            } else {
                format!("{prompt}\n\n{typed}")
            };
            input.set_value(text, window, cx);
        });
    }

    /// Proportionally synchronizes all other Arena column scroll handles to match `source_idx`.
    ///
    /// Protected by a re-entrancy guard so syncing never triggers feedback loops.
    pub fn sync_arena_scroll_from(&mut self, source_idx: usize) {
        if !self.state.arena_sync_scroll || self.arena_sync_in_progress {
            return;
        }
        let Some(src_handle) = self.arena_scroll_handles.get(source_idx) else {
            return;
        };

        self.arena_sync_in_progress = true;
        let src_offset = src_handle.offset();
        let src_y = (-f32::from(src_offset.y)).max(0.0);
        let src_max = f32::from(src_handle.max_offset().y).max(0.0);
        let ratio = if src_max > 0.0 {
            Some((src_y / src_max).clamp(0.0, 1.0))
        } else {
            None
        };

        for (idx, handle) in self.arena_scroll_handles.iter().enumerate() {
            if idx == source_idx {
                if let Some(slot) = self.arena_last_offsets.get_mut(idx) {
                    *slot = f32::from(src_offset.y);
                }
                continue;
            }
            let cur = handle.offset();
            let dst_max = f32::from(handle.max_offset().y).max(0.0);
            let target_y = match ratio {
                Some(r) if dst_max > 0.0 => -(r * dst_max),
                Some(_) => f32::from(src_offset.y),
                None => {
                    if dst_max > 0.0 {
                        f32::from(src_offset.y).clamp(-dst_max, 0.0)
                    } else {
                        f32::from(src_offset.y)
                    }
                }
            };
            if (f32::from(cur.y) - target_y).abs() > 0.25 {
                handle.set_offset(point(cur.x, px(target_y)));
            }
            if let Some(slot) = self.arena_last_offsets.get_mut(idx) {
                *slot = target_y;
            }
        }
        self.arena_sync_in_progress = false;
    }

    /// Scrolls every Arena column back to the top without triggering proportional sync.
    pub(super) fn reset_arena_scroll(&mut self) {
        for (handle, last_offset) in self
            .arena_scroll_handles
            .iter()
            .zip(&mut self.arena_last_offsets)
        {
            handle.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)));
            *last_offset = 0.0;
        }
    }

    pub(super) fn sync_arena_scroll_from_drift(&mut self) {
        if self.state.mode != AppMode::Arena || self.arena_sync_in_progress {
            return;
        }
        let mut drifted_idx: Option<usize> = None;
        for (idx, handle) in self.arena_scroll_handles.iter().enumerate() {
            let current_y = f32::from(handle.offset().y);
            let prev_y = self.arena_last_offsets.get(idx).copied().unwrap_or(0.0);
            if (current_y - prev_y).abs() > 0.25 {
                drifted_idx = Some(idx);
                break;
            }
        }
        if let Some(source_idx) = drifted_idx {
            if self.state.arena_sync_scroll {
                self.sync_arena_scroll_from(source_idx);
            } else {
                for (idx, handle) in self.arena_scroll_handles.iter().enumerate() {
                    if let Some(slot) = self.arena_last_offsets.get_mut(idx) {
                        *slot = f32::from(handle.offset().y);
                    }
                }
            }
        }
    }

    /// Scrolls the horizontal Arena column track so `column_index` sits cleanly inside the viewport.
    pub fn scroll_arena_column_into_view(
        &self,
        column_index: usize,
        col_width: f32,
        available_width: f32,
        col_count: usize,
    ) {
        let target_x = crate::views::arena::arena_column_scroll_target_x(
            column_index,
            col_width,
            available_width,
            col_count,
            f32::from(self.arena_track_scroll_handle.max_offset().x),
        );
        self.arena_track_scroll_handle
            .set_offset(point(px(-target_x), px(0.)));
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
        match self.state.pending_arena_retry_column.take() {
            Some(idx) => self.retry_arena_column_inner(idx, true, cx),
            None => self.submit_arena_inner(true, window, cx),
        }
    }

    /// Returns `true` when sending to `targets` needs an over-budget confirmation first.
    fn arena_send_needs_budget_confirm(&self, targets: &[ArenaTarget]) -> bool {
        self.state
            .requires_over_budget_confirm(targets.iter().any(|t| {
                !self
                    .state
                    .is_free_request(t.provider_id, t.provider_kind, &t.model_id)
            }))
    }

    /// Opens Arena mode with the open conversation up to `leaf_id` as context.
    pub(crate) fn open_arena_from(
        &mut self,
        leaf_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.set_arena_branch_point(leaf_id) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Arena unavailable here",
                "Wait for the current reply to finish, or stop it first.",
            );
            cx.notify();
            return;
        }
        self.state.arena_history.open = false;
        self.state.arena_leaderboard.open = false;
        self.set_mode(AppMode::Arena, window, cx);
        self.ensure_arena_composer_input(window, cx)
            .update(cx, |s, cx| s.focus(window, cx));
    }

    pub(crate) fn stop_arena_column(&mut self, column_index: usize, cx: &mut Context<Self>) {
        if let Some(session_id) = self.state.arena_session.as_ref().map(|s| s.id) {
            self.emit_command(AppCommand::StopArenaColumn {
                session_id,
                column_index,
            });
        }
        cx.notify();
    }

    pub(crate) fn retry_arena_column(&mut self, column_index: usize, cx: &mut Context<Self>) {
        self.retry_arena_column_inner(column_index, false, cx);
    }

    fn retry_arena_column_inner(
        &mut self,
        column_index: usize,
        bypass_budget_confirm: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, params)) = self.state.arena_session.as_ref().and_then(|session| {
            let col = session.columns.get(column_index)?;
            (!col.status.is_in_progress()).then(|| (session.id, col.params.clone()))
        }) else {
            return;
        };
        let Some(mut target) = self
            .state
            .resolved_arena_targets()
            .into_iter()
            .nth(column_index)
        else {
            return;
        };
        // Compare like with like: the retry uses the parameters the column first ran with.
        target.params = params;
        // The answer stays on screen if the provider is unclear. Whether the chat of this run may
        // go to a hosted card is up to the engine, because another chat can be open here.
        if let Some(message) = self.state.loading_message(NOTHING_SENT) {
            self.ask_for_provider(message, cx);
            return;
        }
        match self.state.request_provider_id(
            target.provider_id,
            target.provider_kind,
            &target.model_id,
        ) {
            Ok(id) => target.provider_id = id,
            Err(err) => {
                let message = if self.state.is_arena_blind_hidden() {
                    let display_pos = self
                        .state
                        .arena_display_position(column_index)
                        .unwrap_or(column_index);
                    format!(
                        "{}: Provider needs attention. Reveal models to configure providers.",
                        crate::state::blind_model_label(display_pos)
                    )
                } else {
                    format!("{}: {err}", target.model_id)
                };
                self.ask_for_provider(message, cx);
                return;
            }
        }
        if !bypass_budget_confirm
            && self.arena_send_needs_budget_confirm(std::slice::from_ref(&target))
        {
            self.state.pending_arena_over_budget_confirm = true;
            self.state.pending_arena_retry_column = Some(column_index);
            cx.notify();
            return;
        }
        if self.arena_copied_column == Some((session_id, column_index)) {
            self.arena_copied_column = None;
            self.arena_copied_reset_task = None;
        }
        self.emit_arena_command(AppCommand::RetryArenaColumn {
            window_id: self.state.window_id,
            session_id,
            column_index,
            target,
            may_leave_device: false,
        });
        cx.notify();
    }

    /// Copies a column's live response text to the clipboard without changing the picked winner.
    pub(crate) fn copy_arena_column(
        &mut self,
        session_id: ArenaSessionId,
        column_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some((model_id, content)) = self.state.arena_session.as_ref().and_then(|session| {
            if session.id != session_id {
                return None;
            }
            let col = session.columns.get(column_index)?;
            if col.content.trim().is_empty() {
                return None;
            }
            Some((col.model_id.clone(), col.content.clone()))
        }) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(content));
        self.arena_copied_column = Some((session_id, column_index));
        let target = if self.state.is_arena_blind_hidden() {
            let display_pos = self
                .state
                .arena_display_position(column_index)
                .unwrap_or(column_index);
            crate::state::blind_model_label(display_pos)
        } else if model_id.is_empty() {
            format!("column {}", column_index + 1)
        } else {
            format!("column {} ({model_id})", column_index + 1)
        };
        self.state
            .announce(format!("Copied response from {target}"));
        self.arena_copied_reset_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(ARENA_COPY_FEEDBACK_DURATION)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.arena_copied_column == Some((session_id, column_index)) {
                    this.arena_copied_column = None;
                    this.arena_copied_reset_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Emits an Arena request and keeps it in case the engine asks about it.
    fn emit_arena_command(&mut self, command: AppCommand) {
        self.state.pending_arena_leave = None;
        self.state.submitted_arena_command = Some(command.clone());
        self.emit_command(command);
    }

    /// Sends the Arena request that was held because its chat ran locally.
    pub(crate) fn confirm_arena_leaves_device(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_arena_composer_input(window, cx);
        let is_current = self
            .state
            .active_arena_leave(&input.read(cx).value())
            .is_some();
        let Some(pending) = self.state.pending_arena_leave.take().filter(|_| is_current) else {
            cx.notify();
            return;
        };
        let mut command = pending.command;
        match &mut command {
            AppCommand::RunArenaFromConversation {
                may_leave_device, ..
            } => {
                *may_leave_device = pending.columns;
                input.update(cx, |s, cx| s.set_value("", window, cx));
            }
            AppCommand::RetryArenaColumn {
                may_leave_device, ..
            } => *may_leave_device = true,
            _ => {}
        }
        self.emit_arena_command(command);
        cx.notify();
    }

    /// Continues a completed Arena column in chat.
    ///
    /// A run that continued a conversation goes back to it, with the answers as branches. Any
    /// other run becomes a new conversation.
    pub(crate) fn continue_arena_column(
        &mut self,
        session_id: shale_core::ArenaSessionId,
        column_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let blind = self.state.is_arena_blind_hidden();
        let Some(session) = self
            .state
            .arena_session
            .as_mut()
            .filter(|s| s.id == session_id)
        else {
            return;
        };
        let Some(col) = session
            .columns
            .get(column_index)
            .filter(|col| col.has_answer())
        else {
            return;
        };
        let Some(context) = session.context else {
            let prompt = session.prompt.clone();
            let response = col.content.clone();
            let col = col.clone();
            let source = self.state.arena_answer_source(&col);
            let is_imported = session_id.is_foreign();
            let answer = PromotedAnswer {
                text: response,
                reasoning: None,
                status: shale_core::MessageStatus::Complete,
                usage: col.usage,
                latency: col.latency,
                pricing: col.pricing,
            };
            self.emit_promote_to_chat(prompt, answer, source, is_imported);
            self.set_mode(AppMode::Chat, window, cx);
            return;
        };
        let _ = session.pick_winner_with_blind(column_index, blind);
        let conversation_id = context.conversation_id;
        self.emit_command(AppCommand::PickArenaWinner {
            session_id,
            column_index,
            blind,
        });
        if self.state.active_tree.as_ref().map(|t| t.conversation().id) != Some(conversation_id) {
            self.state.highlighted_message_id = None;
            self.emit_command(AppCommand::SelectConversation { conversation_id });
        }
        self.set_mode(AppMode::Chat, window, cx);
    }

    fn submit_arena_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let arena_input = self.ensure_arena_composer_input(window, cx);
        let prompt = arena_input.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        // Running with edits still in the parameter editor must use them, not drop them.
        if !self.apply_arena_param_editor(cx) {
            return;
        }
        // The columns may still name built-in cards.
        if let Some(message) = self.state.loading_message(NOTHING_SENT) {
            self.ask_for_provider(message, cx);
            return;
        }
        let mut targets: Vec<ArenaTarget> = self.state.resolved_arena_targets();
        // Keyboard submits bypass the disabled Run button. Keep the prompt: the notice above it
        // already says which provider needs attention.
        if targets.is_empty() || !self.state.unready_arena_targets().is_empty() {
            return;
        }
        // An unclear column holds back only itself. The engine shows the reason in that column.
        let mut refused = Vec::new();
        for (index, target) in targets.iter_mut().enumerate() {
            match self.state.request_provider_id(
                target.provider_id,
                target.provider_kind,
                &target.model_id,
            ) {
                Ok(id) => target.provider_id = id,
                Err(err) => {
                    // The engine knows neither the active preset nor which card lists the model
                    // and might accept the ID, so the column must say that it is undecided. It
                    // sees a removed card itself, and then names that reason.
                    if !matches!(err, ProviderChoiceError::Unavailable(_)) {
                        target.provider_id = Some(ProviderId::UNRESOLVED);
                    }
                    refused.push(format!("Column {} ({}): {err}", index + 1, target.model_id));
                }
            }
        }
        if refused.len() == targets.len() {
            let message = if self.state.is_arena_blind_hidden() {
                "One or more models need provider setup. Reveal models to configure providers."
                    .to_owned()
            } else {
                refused.join("\n")
            };
            self.ask_for_provider(message, cx);
            return;
        }
        if !bypass_budget_confirm && self.arena_send_needs_budget_confirm(&targets) {
            self.state.pending_arena_over_budget_confirm = true;
            self.state.pending_arena_retry_column = None;
            cx.notify();
            return;
        }
        self.state.pending_arena_over_budget_confirm = false;
        if !refused.is_empty() {
            let message = if self.state.arena_blind_mode {
                "One or more models need provider setup. Reveal models to configure providers."
                    .to_owned()
            } else {
                refused.join("\n")
            };
            self.ask_for_provider(message, cx);
        }
        arena_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.arena_restored_prompt = None;
        self.state.arena_slots = targets.clone();
        self.state.arena_history.open = false;
        self.state.arena_leaderboard.open = false;

        if let Some(point) = &self.state.arena_branch_point {
            let run = AppCommand::RunArenaFromConversation {
                window_id: self.state.window_id,
                conversation_id: point.conversation_id,
                leaf_id: point.leaf_id,
                prompt,
                targets,
                // The engine searches only the folders that this conversation uses, which may
                // not be the open one.
                use_knowledge: self.state.knowledge_rag_enabled
                    && !self.state.knowledge_folders.is_empty(),
                may_leave_device: Vec::new(),
            };
            self.emit_arena_command(run);
        } else {
            self.emit_command(AppCommand::RunArena {
                window_id: self.state.window_id,
                prompt,
                targets,
            });
        }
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
}
