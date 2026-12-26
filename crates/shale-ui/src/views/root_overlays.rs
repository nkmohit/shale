//! Opens, moves through and closes the command palette, the model picker, the global search and
//! the shortcut list.

use std::sync::Arc;

use gpui_kit::{App, Context, Focusable, ScrollStrategy, Window, point, px};

use super::approval_keys::ApprovalKeyGuard;
use crate::model_picker::ModelPickerMatches;
use crate::state::{ModelPickerOption, ModelPickerTarget};

use super::{ShaleRootView, overlays};

impl ShaleRootView {
    /// Toggles the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`).
    pub fn toggle_keyboard_cheatsheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.keyboard_cheatsheet_open {
            self.close_keyboard_cheatsheet(window, cx);
        } else {
            self.open_keyboard_cheatsheet(window, cx);
        }
    }

    /// Opens the Keyboard Cheat-Sheet and moves focus into it.
    pub(crate) fn open_keyboard_cheatsheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.notification_history_open = false;
        self.close_quick_ask_state(cx);
        self.state.keyboard_cheatsheet_open = true;
        // The sheet has no focusable control, so focus its card: that activates the Tab trap.
        self.dialog_overlay_focus.focus(window, cx);
        cx.notify();
    }

    /// Closes the Keyboard Cheat-Sheet and returns focus to the control that opened it.
    pub(crate) fn close_keyboard_cheatsheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.keyboard_cheatsheet_open = false;
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    /// Returns `true` when any modal overlay is currently open above the main workspace.
    pub(crate) fn has_modal_overlay_open(&self) -> bool {
        self.state.quick_ask_open
            || self.is_dialog_overlay_open()
            || self.state.pending_delete.is_some()
            || !self.state.pending_open_confirm.is_empty()
    }

    /// Returns `true` when the Command Palette, model picker, Global Search, or Keyboard
    /// Cheat-Sheet is open. Quick Ask keeps its own focus bookkeeping.
    pub(crate) fn is_dialog_overlay_open(&self) -> bool {
        self.state.command_palette_open
            || self.state.global_search_open
            || self.state.model_picker_target.is_some()
            || self.state.keyboard_cheatsheet_open
            || self.state.folder_ui.editor.is_some()
            || self.state.notification_history_open
    }

    /// Remembers the focused control so closing the overlay about to open can return to it.
    ///
    /// Call this before closing any overlay that is being replaced. When one overlay replaces
    /// another (for example the palette opening Global Search), the first origin is kept: the
    /// replaced overlay's input is about to disappear.
    pub(crate) fn capture_dialog_overlay_origin(&mut self, window: &Window, cx: &gpui_kit::App) {
        if self.is_dialog_overlay_open() || self.dialog_overlay_focus.contains_focused(window, cx) {
            return;
        }
        self.dialog_overlay_origin = window.focused(cx).map(|handle| (self.state.mode, handle));
    }

    /// Returns focus to the control that opened the dialog overlay.
    ///
    /// Falls back to Quick Ask when it is still open underneath, otherwise to the root view, when
    /// there was no such control or the workspace mode it belonged to is no longer shown.
    pub(crate) fn restore_dialog_overlay_origin(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Enter may have closed the overlay and still be held. Its repeats must not press the
        // control that gets the focus back, for example Send or Approve.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        match self.dialog_overlay_origin.take() {
            Some((mode, origin)) if mode == self.state.mode => origin.focus(window, cx),
            _ if self.state.quick_ask_open => {
                let input = self.ensure_quick_ask_input(window, cx);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            _ => self.focus_handle.focus(window, cx),
        }
    }

    /// Opens the Command Palette overlay with a cleared query and focuses its search input.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.command_palette_open = true;
        self.palette_opened_for_tool_call = self.state.first_pending_tool_call_id();
        self.state.command_palette_query.clear();
        self.reset_palette_selection();
        self.state.command_palette_no_match_feedback = false;
        self.palette_model_rows.take();
        let palette_input = self.ensure_palette_input(window, cx);
        palette_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the Command Palette overlay and clears its query, selection, and feedback state.
    ///
    /// Leaves focus alone: callers follow with [`Self::restore_dialog_overlay_origin`] unless
    /// another view takes focus.
    pub(crate) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.palette_model_rows.take();
        self.state.command_palette_query.clear();
        self.reset_palette_selection();
        self.state.command_palette_no_match_feedback = false;
        if let Some(palette_input) = &self.palette_input {
            palette_input.update(cx, |input, cx| {
                if !input.value().is_empty() {
                    input.set_value("", window, cx);
                }
            });
        }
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
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.slash_menu_open = false;
        self.state.model_picker_target = Some(target);
        self.state.model_picker_query.clear();
        self.state.model_picker_selected = 0;
        self.scroll_model_picker_to_top();
        let picker_input = self.ensure_model_picker_input(window, cx);
        picker_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the model picker overlay and clears its query and selection state.
    ///
    /// Leaves focus alone, like [`Self::close_command_palette`].
    pub(crate) fn close_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.model_picker_target = None;
        self.state.model_picker_query.clear();
        self.state.model_picker_selected = 0;
        if let Some(picker_input) = &self.model_picker_input {
            picker_input.update(cx, |input, cx| {
                if !input.value().is_empty() {
                    input.set_value("", window, cx);
                }
            });
        }
    }

    /// Moves the keyboard highlight inside the model picker overlay.
    pub(crate) fn move_model_picker_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let matches = self.model_picker_matches(cx);
        let len = matches.len();
        if len == 0 {
            self.state.model_picker_selected = 0;
            return;
        }
        let cur = self.state.model_picker_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.select_model_picker_position(next, &matches, cx);
    }

    /// Returns the models matching the text in the model picker's search input.
    pub(crate) fn model_picker_matches(&self, cx: &App) -> Arc<ModelPickerMatches> {
        match &self.model_picker_input {
            Some(input) => self.state.model_picker_matches(&input.read(cx).value()),
            None => self
                .state
                .model_picker_matches(&self.state.model_picker_query),
        }
    }

    pub(crate) fn scroll_model_picker_to_top(&mut self) {
        self.model_picker_mark = overlays::ModelPickerMark::Moved;
        self.model_picker_scroll.set_offset(point(px(0.), px(0.)));
        // Replaces a scroll to a row of the previous list that has not been drawn yet.
        self.model_picker_scroll
            .scroll_to_item(0, ScrollStrategy::Nearest);
    }

    /// Requests a scroll just far enough to show the model at `position` in the next frame.
    fn scroll_to_model_picker_position(&self, position: usize, matches: &ModelPickerMatches) {
        // The first model brings the heading above it into view too.
        let row = if position == 0 {
            Some(0)
        } else {
            matches.row_of(position)
        };
        if let Some(row) = row {
            self.model_picker_scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    /// Highlights the model at `position` and scrolls just far enough to show it.
    fn select_model_picker_position(
        &mut self,
        position: usize,
        matches: &ModelPickerMatches,
        cx: &mut Context<Self>,
    ) {
        self.state.model_picker_selected = position;
        // A move that starts from a replaced mark the user has not seen is no choice either.
        if self.model_picker_mark != overlays::ModelPickerMark::Replaced {
            self.model_picker_mark = overlays::ModelPickerMark::Moved;
        }
        self.scroll_to_model_picker_position(position, matches);
        cx.notify();
    }

    /// Records that the highlighted model is part of the frame being drawn.
    pub(crate) fn note_model_picker_mark_drawn(&mut self, window: &mut Window, cx: &Context<Self>) {
        if self.model_picker_mark != overlays::ModelPickerMark::Replaced {
            self.model_picker_mark = overlays::ModelPickerMark::Shown;
            return;
        }
        // GPUI also draws a changed window right before it handles a key, without presenting it.
        // Only at the next frame has the user had a chance to see the new mark.
        cx.on_next_frame(window, |this, _, _| {
            if this.model_picker_mark == overlays::ModelPickerMark::Replaced {
                this.model_picker_mark = overlays::ModelPickerMark::Shown;
            }
        });
    }

    /// Moves the highlight for Page Up, Page Down, Home and End while the picker's input is
    /// focused. Unlike the arrow keys these stop at both ends. Returns whether `key` was used.
    /// Without a result it is not, so that Home and End move the text cursor of the search field.
    pub(super) fn page_model_picker_selection(
        &mut self,
        key: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(key, "home" | "end" | "pageup" | "pagedown")
            || self.state.model_picker_target.is_none()
            || !self
                .model_picker_input
                .as_ref()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window))
        {
            return false;
        }
        let matches = self.model_picker_matches(cx);
        let Some(last) = matches.len().checked_sub(1) else {
            return false;
        };
        let current = self.state.model_picker_selected.min(last);
        let page = overlays::model_picker_page_len(self.model_picker_scroll.bounds().size.height);
        let next = match key {
            "home" => 0,
            "end" => last,
            "pageup" => current.saturating_sub(page),
            _ => (current + page).min(last),
        };
        self.select_model_picker_position(next, &matches, cx);
        true
    }

    /// Keeps the same model highlighted, at the same place on screen, when an event has changed the
    /// list while the picker is open. If that model is gone, the nearest one left takes the mark,
    /// is scrolled into view, and cannot be picked with Return before it was on screen as marked.
    pub(super) fn keep_model_picker_selection(
        &mut self,
        shown: &Arc<ModelPickerMatches>,
        cx: &App,
    ) {
        let matches = self.model_picker_matches(cx);
        if Arc::ptr_eq(shown, &matches) {
            return;
        }
        let old = self
            .state
            .model_picker_selected
            .min(shown.len().saturating_sub(1));
        let nearest = shown.nearest_in(old, &matches);
        let new = nearest.map_or(0, |(_, new)| new);
        self.state.model_picker_selected = new;
        if let Some((near, new)) = nearest {
            let mut offset = self.model_picker_scroll.offset();
            offset.y += overlays::model_picker_option_top(shown, near)
                - overlays::model_picker_option_top(&matches, new);
            self.model_picker_scroll.set_offset(offset);
        }
        if nearest.is_none_or(|(near, _)| near != old) {
            self.model_picker_mark = overlays::ModelPickerMark::Replaced;
        }
        // A scroll that was not drawn yet still names a row of the old list, so request it again.
        // A mark that was already shown stays put, as the user may have scrolled away from it.
        if self.model_picker_mark != overlays::ModelPickerMark::Shown {
            self.scroll_to_model_picker_position(new, &matches);
        }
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
            _ if self.refuse_choice_while_loading(cx) => {}
            ModelPickerTarget::ActiveChat => {
                self.state.select_model_with_provider(
                    option.provider_id,
                    option.provider,
                    option.model_id.clone(),
                );
                self.bind_active_conversation();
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
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    /// Applies the currently highlighted option in the model picker overlay.
    pub(crate) fn apply_selected_model_picker_option(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.model_picker_target.is_none()
            || self.model_picker_mark == overlays::ModelPickerMark::Replaced
        {
            return;
        }
        let matches = self.model_picker_matches(cx);
        let idx = self
            .state
            .model_picker_selected
            .min(matches.len().saturating_sub(1));
        if let Some(opt) = matches.option_at(idx) {
            self.apply_model_picker_option(opt, window, cx);
        }
    }

    /// Opens the Global Search overlay and focuses its search input.
    pub fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.global_search_open = true;
        self.state.global_search_selected = 0;
        let search_input = self.ensure_global_search_input(window, cx);
        search_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Returns `true` when keyboard focus is on a Global Search control other than its input.
    pub(super) fn is_global_search_filter_focused(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> bool {
        self.dialog_overlay_focus.contains_focused(window, cx)
            && !self.dialog_overlay_focus.is_focused(window)
            && self
                .global_search_input
                .as_ref()
                .is_none_or(|input| !input.read(cx).focus_handle(cx).is_focused(window))
    }
}
