//! Quick Ask lifecycle, modal overlay open/close, model picker, In-Chat Find, and Arena scroll sync.

use gpui_kit::{Context, ListOffset, Pixels, Window, point, px};
use shale_core::{AppCommand, Message, MessageId, ProviderId, ProviderKind};

use crate::state::{
    AppMode, InChatFindField, InChatFindMatch, ModelPickerOption, ModelPickerTarget, PendingSend,
};

use super::ShaleRootView;

impl ShaleRootView {
    /// Toggles the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`).
    pub fn toggle_keyboard_cheatsheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        let opening = !self.state.keyboard_cheatsheet_open;
        if opening {
            self.close_quick_ask_state(cx);
        }
        self.state.keyboard_cheatsheet_open = opening;
        if !self.state.keyboard_cheatsheet_open {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Selects a model inside Quick Ask's inline picker and refocuses the prompt input (#157).
    pub(crate) fn select_quick_ask_model(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .select_quick_ask_model(provider_id, provider, model_id);
        if !self.state.quick_ask.is_streaming {
            self.state.quick_ask.error = None;
        }
        self.quick_ask_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Resolves the [`ProviderId`] to attach to Quick Ask requests and promotions.
    pub(super) fn resolved_quick_ask_provider_id(&self) -> Option<ProviderId> {
        let provider = self.state.quick_ask.provider;
        self.state.quick_ask.provider_id.or_else(|| {
            if self.state.active_provider == provider {
                self.state.active_provider_id
            } else {
                None
            }
        })
    }

    /// Streams an ephemeral Quick Ask answer in place inside the Quick Ask card (#114).
    pub(crate) fn submit_quick_ask(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.quick_ask_input.read(cx).value().to_string();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        if prompt.trim().is_empty() {
            return;
        }

        self.state.quick_ask.model_picker_open = false;

        if self.state.is_quick_ask_provider_missing_key() {
            let provider_label = self.state.quick_ask_provider_label();
            self.state.quick_ask.prompt = prompt;
            self.state.quick_ask.error = Some(format!(
                "{provider_label}: API key is not configured. Switch models or add a key in Settings → Providers."
            ));
            cx.notify();
            return;
        }

        let request_id = self.state.quick_ask.next_request_id.max(1);
        self.state.quick_ask.next_request_id = request_id.saturating_add(1);
        let provider = self.state.quick_ask.provider;
        let provider_id = self.resolved_quick_ask_provider_id();
        let model_id = self.state.quick_ask.model_id.clone();
        let params = self.state.model_params.clone();

        self.state.quick_ask.clear_answer();
        self.state.quick_ask.prompt = prompt.clone();
        self.state.quick_ask.answered_prompt = Some(prompt.clone());
        self.state.quick_ask.is_streaming = true;
        self.state.quick_ask.active_request_id = Some(request_id);

        self.emit_command(AppCommand::RunQuickAsk {
            request_id,
            prompt,
            provider_id,
            provider,
            model_id,
            params,
        });
        cx.notify();
    }

    /// Cancels any active in-place Quick Ask stream without dismissing the card (#114).
    pub(crate) fn cancel_quick_ask(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask.is_streaming || self.state.quick_ask.active_request_id.is_some() {
            let request_id = self.state.quick_ask.active_request_id.take();
            self.state.quick_ask.is_streaming = false;
            self.state.quick_ask.response_status = Some(shale_core::MessageStatus::Cancelled);
            self.emit_command(AppCommand::CancelQuickAsk { request_id });
            cx.notify();
        }
    }

    /// Promotes Quick Ask into Chat mode (and triggers generation when no clean matching answer exists) (#29).
    pub(crate) fn promote_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.quick_ask_input.read(cx).value().to_string();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        if prompt.trim().is_empty() {
            return;
        }
        self.state.quick_ask.model_picker_open = false;
        // Only promote the in-place answer when it cleanly completed for this exact prompt.
        // Mid-stream, cancelled, errored, or edited prompts stream fresh in the new conversation.
        let can_promote_answer = self.state.quick_ask.has_promotable_answer_for(&prompt);
        if !can_promote_answer && self.state.is_quick_ask_provider_missing_key() {
            let provider_label = self.state.quick_ask_provider_label();
            self.state.quick_ask.prompt = prompt;
            self.state.quick_ask.error = Some(format!(
                "{provider_label}: API key is not configured. Switch models or add a key in Settings → Providers."
            ));
            cx.notify();
            return;
        }
        self.cancel_quick_ask(cx);
        self.state.quick_ask.prompt = prompt.clone();
        let response = if can_promote_answer {
            self.state.quick_ask.response.clone()
        } else {
            String::new()
        };
        let usage = if can_promote_answer {
            self.state.quick_ask.usage
        } else {
            None
        };
        let latency = if can_promote_answer {
            self.state.quick_ask.latency
        } else {
            None
        };
        let provider_id = self.resolved_quick_ask_provider_id();
        let provider = self.state.quick_ask.provider;
        let model_id = self.state.quick_ask.model_id.clone();

        // Clear stale answer state so reopening Quick Ask never pairs an old answer with a new prompt.
        self.state.quick_ask.clear_answer();

        if response.trim().is_empty() {
            // Queue pending send so the engine creates a persisted conversation and immediately streams a reply
            let title: String = prompt.chars().take(48).collect();
            self.state.pending_send = Some(PendingSend {
                content: prompt,
                attachments: Vec::new(),
                provider_id,
                provider,
                model_id,
                params: self.state.model_params.clone(),
                use_knowledge: false,
            });
            self.emit_command(AppCommand::CreateConversation {
                title: Some(title),
                folder_id: None,
                preset_id: self.state.active_preset_id,
            });
        } else {
            self.emit_command(AppCommand::PromoteQuickAsk {
                prompt,
                response,
                provider,
                model_id,
                usage,
                latency,
            });
        }

        if self.state.standalone_quick_ask {
            window.remove_window();
        } else {
            self.set_mode(AppMode::Chat, window, cx);
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Transfers Quick Ask's prompt into the Arena composer and opens Arena mode (#29).
    pub(crate) fn open_quick_ask_in_arena(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.quick_ask_input.read(cx).value().to_string();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        self.cancel_quick_ask(cx);
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.clear_answer();
        if !prompt.trim().is_empty() {
            self.state.quick_ask.prompt = prompt.clone();
            self.arena_composer_input.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
            });
        }
        self.set_mode(AppMode::Arena, window, cx);
        self.arena_composer_input
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Dismisses Quick Ask overlay (or closes the window in standalone `--quick-ask` mode) (#29).
    pub(crate) fn dismiss_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_quick_ask(cx);
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.clear_answer();
        if self.state.standalone_quick_ask {
            window.remove_window();
            return;
        }
        self.state.quick_ask_open = false;
        if let Some(prev) = self.quick_ask_previous_focus.take() {
            prev.focus(window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Opens the Command Palette overlay with a cleared query and focuses its search input.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.command_palette_open = true;
        self.state.command_palette_query.clear();
        self.state.command_palette_selected = 0;
        self.state.command_palette_no_match_feedback = false;
        self.palette_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the Command Palette overlay and clears its query, selection, and feedback state.
    pub(crate) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.command_palette_query.clear();
        self.state.command_palette_selected = 0;
        self.state.command_palette_no_match_feedback = false;
        self.palette_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
        });
    }

    /// Opens the filterable, provider-grouped model picker overlay for `target`.
    pub fn open_model_picker(
        &mut self,
        target: ModelPickerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(target, ModelPickerTarget::ArenaSlot(_)) && self.state.is_arena_streaming() {
            return;
        }
        self.close_command_palette(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.slash_menu_open = false;
        self.state.model_picker_target = Some(target);
        self.state.model_picker_query.clear();
        self.state.model_picker_selected = 0;
        self.model_picker_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the model picker overlay and clears its query and selection state.
    pub(crate) fn close_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.model_picker_target = None;
        self.state.model_picker_query.clear();
        self.state.model_picker_selected = 0;
        self.model_picker_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
        });
    }

    /// Moves the keyboard highlight inside the model picker overlay.
    pub(crate) fn move_model_picker_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let query = self.model_picker_input.read(cx).value().to_string();
        let len = self.state.filtered_model_picker_options(&query).len();
        if len == 0 {
            self.state.model_picker_selected = 0;
            return;
        }
        let cur = self.state.model_picker_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.state.model_picker_selected = next;
        cx.notify();
    }

    /// Applies `option` to the current [`ModelPickerTarget`] and closes the picker.
    pub(crate) fn apply_model_picker_option(
        &mut self,
        option: &ModelPickerOption,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.state.model_picker_target else {
            return;
        };
        match target {
            ModelPickerTarget::ActiveChat => {
                self.state.select_model_with_provider(
                    option.provider_id,
                    option.provider,
                    option.model_id.clone(),
                );
                self.persist_preferences();
            }
            ModelPickerTarget::ArenaSlot(slot_idx) => {
                self.state.set_arena_slot_model(
                    slot_idx,
                    option.provider_id,
                    option.provider,
                    option.model_id.clone(),
                );
            }
        }
        self.close_model_picker(window, cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Applies the currently highlighted option in the model picker overlay.
    pub(crate) fn apply_selected_model_picker_option(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.model_picker_input.read(cx).value().to_string();
        let options = self.state.filtered_model_picker_options(&query);
        if options.is_empty() {
            return;
        }
        let idx = self.state.model_picker_selected.min(options.len() - 1);
        if let Some(opt) = options.get(idx).cloned() {
            self.apply_model_picker_option(&opt, window, cx);
        }
    }

    /// Opens the Global Search overlay and focuses its search input.
    pub fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.keyboard_cheatsheet_open = false;
        self.state.global_search_open = true;
        self.state.global_search_selected = 0;
        self.global_search_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Opens the floating In-Chat Find bar (`Cmd/Ctrl-F`) and focuses its search input.
    pub fn open_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        let was_open = self.state.in_chat_find_open;
        let old_rows = if was_open {
            self.state.in_chat_find_matched_rows.clone()
        } else {
            Vec::new()
        };
        self.state.in_chat_find_open = true;
        self.state.recompute_in_chat_find_matches();
        self.sync_highlighted_in_chat_match();
        let new_rows = self.state.in_chat_find_matched_rows.clone();
        if !was_open || old_rows != new_rows {
            self.remeasure_changed_find_rows(&old_rows, &new_rows, cx);
        }
        self.scroll_to_current_in_chat_match(cx);
        self.in_chat_find_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Closes the floating In-Chat Find bar and returns keyboard focus to the root view.
    pub fn close_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_in_chat_find_state(cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Updates In-Chat Find query, recomputes matches, and remeasures only affected rows.
    pub(super) fn apply_in_chat_find_query_change(
        &mut self,
        query: String,
        cx: &mut Context<Self>,
    ) {
        if query == self.state.in_chat_find_query {
            return;
        }
        let old_rows = self.state.in_chat_find_matched_rows.clone();
        let old_matches = self.state.in_chat_find_matches.clone();
        self.state.in_chat_find_query = query;
        self.state.in_chat_find_current = 0;
        self.state.recompute_in_chat_find_matches();
        self.sync_highlighted_in_chat_match();
        if old_matches != self.state.in_chat_find_matches {
            let new_rows = self.state.in_chat_find_matched_rows.clone();
            self.remeasure_changed_find_rows(&old_rows, &new_rows, cx);
        }
        self.scroll_to_current_in_chat_match(cx);
    }

    /// Closes In-Chat Find state, collapses any reasoning drawers auto-expanded by Find,
    /// and remeasures only the previously highlighted or auto-expanded rows.
    pub(super) fn close_in_chat_find_state(&mut self, cx: &mut Context<Self>) {
        let mut affected_rows = self.state.in_chat_find_matched_rows.clone();
        if !self.state.in_chat_find_auto_expanded_reasoning.is_empty() {
            let auto_expanded: Vec<MessageId> = self
                .state
                .in_chat_find_auto_expanded_reasoning
                .drain()
                .collect();
            for msg_id in &auto_expanded {
                self.state.expanded_reasoning.remove(msg_id);
            }
            for (row_ix, msg) in self.state.active_messages().iter().enumerate() {
                if auto_expanded.contains(&msg.id) {
                    affected_rows.push(row_ix);
                }
            }
            affected_rows.sort_unstable();
            affected_rows.dedup();
        }
        self.state.in_chat_find_open = false;
        self.state.highlighted_message_id = None;
        self.remeasure_changed_find_rows(&affected_rows, &[], cx);
    }

    /// Remeasures only the union of `old_rows` and `new_rows` (both sorted and deduplicated),
    /// coalescing adjacent row indices into contiguous `remeasure_items` ranges.
    pub(super) fn remeasure_changed_find_rows(
        &mut self,
        old_rows: &[usize],
        new_rows: &[usize],
        cx: &mut Context<Self>,
    ) {
        if old_rows.is_empty() && new_rows.is_empty() {
            return;
        }
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut push_row = |row: usize| {
            if let Some(last) = ranges.last_mut()
                && last.end == row
            {
                last.end = row + 1;
            } else if ranges.last().is_none_or(|last| last.end < row) {
                ranges.push(row..row + 1);
            }
        };
        let (mut i, mut j) = (0usize, 0usize);
        while i < old_rows.len() && j < new_rows.len() {
            match old_rows[i].cmp(&new_rows[j]) {
                std::cmp::Ordering::Less => {
                    push_row(old_rows[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    push_row(new_rows[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    push_row(old_rows[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        for &row in &old_rows[i..] {
            push_row(row);
        }
        for &row in &new_rows[j..] {
            push_row(row);
        }

        if ranges.is_empty() {
            return;
        }
        self.scroller.update(cx, |s, cx| {
            for range in ranges {
                s.remeasure_items(range, cx);
            }
        });
    }

    /// Advances In-Chat Find to the next occurrence and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_next(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + 1) % len;
        let expanded_changed = self.sync_highlighted_in_chat_match();
        if expanded_changed && let Some(m) = self.state.current_in_chat_find_match() {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(m.row_ix..m.row_ix + 1, cx));
        }
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Steps In-Chat Find to the previous occurrence and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_prev(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + len - 1) % len;
        let expanded_changed = self.sync_highlighted_in_chat_match();
        if expanded_changed && let Some(m) = self.state.current_in_chat_find_match() {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(m.row_ix..m.row_ix + 1, cx));
        }
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Syncs `highlighted_message_id` to the active occurrence and expands collapsible
    /// reasoning when the active occurrence resides inside `Message::reasoning`.
    /// Returns `true` if a collapsed reasoning section was newly expanded.
    pub(super) fn sync_highlighted_in_chat_match(&mut self) -> bool {
        let current = self.state.current_in_chat_find_match();
        self.state.highlighted_message_id = current.map(|m| m.message_id);
        if let Some(m) = current
            && m.field == InChatFindField::Reasoning
            && self.state.expanded_reasoning.insert(m.message_id)
        {
            self.state
                .in_chat_find_auto_expanded_reasoning
                .insert(m.message_id);
            return true;
        }
        false
    }

    pub(super) fn scroll_to_current_in_chat_match(&mut self, cx: &mut Context<Self>) {
        let Some(m) = self.state.current_in_chat_find_match() else {
            return;
        };
        let offset_in_item = self
            .state
            .active_messages()
            .get(m.row_ix)
            .map(|msg| estimate_in_chat_match_offset_px(msg, m))
            .unwrap_or_else(|| px(0.));
        self.scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                ListOffset {
                    item_ix: m.row_ix,
                    offset_in_item,
                },
                cx,
            );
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
}

/// Estimates the vertical pixel offset within a rendered message row for an
/// In-Chat Find occurrence so long messages scroll down to the matching line.
///
/// Leaves a small top-margin lead-in (`64px`) so the matching line stays clear
/// of the floating In-Chat Find bar.
pub(crate) fn estimate_in_chat_match_offset_px(msg: &Message, m: InChatFindMatch) -> Pixels {
    const LINE_HEIGHT_PX: f32 = 20.0;
    const APPROX_CHARS_PER_LINE: usize = 88;
    const TOP_LEAD_IN_PX: f32 = 64.0;

    let text = match m.field {
        InChatFindField::Reasoning => msg.reasoning.as_deref().unwrap_or(""),
        InChatFindField::Content => msg.content.as_str(),
    };
    let prefix = text.get(..m.start).unwrap_or("");
    if prefix.is_empty() {
        return px(0.);
    }

    let mut visual_lines: usize = 0;
    for line in prefix.split('\n') {
        let chars = line.chars().count();
        visual_lines = visual_lines.saturating_add(chars.div_ceil(APPROX_CHARS_PER_LINE).max(1));
    }
    // Subtract 1 because `split('\n')` includes the partial line containing `m.start`.
    let lines_before = visual_lines.saturating_sub(1);
    let estimated_px = lines_before as f32 * LINE_HEIGHT_PX;
    if estimated_px <= TOP_LEAD_IN_PX {
        px(0.)
    } else {
        px(estimated_px - TOP_LEAD_IN_PX)
    }
}
