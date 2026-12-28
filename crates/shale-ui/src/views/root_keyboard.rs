//! Keys that the root view handles itself: focus of the panes, the sidebar tree and live fields.

use gpui_kit::{Context, Focusable, KeyDownEvent, Keystroke, ListOffset, Modifiers, Window, px};
use shale_core::AppCommand;
use shale_core::shortcut::KeyCode;

use super::approval_keys::ApprovalKeyGuard;
use crate::state::{AppMode, SettingsTab, SidebarFocusTarget};

use super::ShaleRootView;

/// Maps an arrow key to a step through a one-dimensional group of controls: `-1` for Up/Left, `1`
/// for Down/Right. Returns `None` for any other key and when a modifier is held.
pub(crate) fn arrow_key_step(event: &KeyDownEvent) -> Option<isize> {
    let keystroke = &event.keystroke;
    if keystroke.modifiers.modified() {
        return None;
    }
    match keystroke.key.as_str() {
        "up" | "left" => Some(-1),
        "down" | "right" => Some(1),
        _ => None,
    }
}

/// Index reached from `current` by `step`, wrapping at both ends of a group of `len` controls.
pub(crate) fn wrapping_step(current: usize, step: isize, len: usize) -> usize {
    (current as isize + step).rem_euclid(len.max(1) as isize) as usize
}

impl ShaleRootView {
    /// Cycles keyboard focus across major workspace regions (`F6` / `Shift+F6`):
    /// Sidebar → Thread → MCP request, if one is shown → Composer → Inspector.
    ///
    /// Does nothing while an overlay is open: the regions are behind it, and focus must not leave it.
    pub fn cycle_pane_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal_overlay_open() {
            return;
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PaneRegion {
            Sidebar,
            Thread,
            Request,
            Composer,
            Inspector,
        }

        let mut regions = Vec::with_capacity(5);
        if !self.state.sidebar_collapsed {
            regions.push(PaneRegion::Sidebar);
        }
        regions.push(PaneRegion::Thread);
        if self.has_elicitation_card() {
            regions.push(PaneRegion::Request);
        }
        regions.push(PaneRegion::Composer);
        if !self.state.inspector_collapsed {
            regions.push(PaneRegion::Inspector);
        }
        if regions.is_empty() {
            return;
        }

        let current_idx = if self.sidebar_list_focus.is_focused(window) {
            regions.iter().position(|r| *r == PaneRegion::Sidebar)
        } else if self.thread_focus.is_focused(window) {
            regions.iter().position(|r| *r == PaneRegion::Thread)
        } else if self.elicitation_focus.contains_focused(window, cx) {
            regions.iter().position(|r| *r == PaneRegion::Request)
        } else if self.inspector_focus.is_focused(window) {
            regions.iter().position(|r| *r == PaneRegion::Inspector)
        } else if self
            .composer_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            regions.iter().position(|r| *r == PaneRegion::Composer)
        } else {
            None
        };

        let len = regions.len();
        let next_idx = match current_idx {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None if forward => self.pane_cycle_index % len,
            None => (len - 1).saturating_sub(self.pane_cycle_index % len),
        };
        self.pane_cycle_index = (next_idx + 1) % len;

        match regions[next_idx] {
            PaneRegion::Sidebar => self.sidebar_list_focus.focus(window, cx),
            PaneRegion::Thread => self.thread_focus.focus(window, cx),
            PaneRegion::Request => self.elicitation_focus.focus(window, cx),
            PaneRegion::Composer => {
                self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            }
            PaneRegion::Inspector => self.inspector_focus.focus(window, cx),
        }
        cx.notify();
    }

    /// Takes over new Quick Ask input text. An answer to another question is archived to history
    /// and cleared, unless it is still arriving or still has to be saved.
    pub(super) fn apply_quick_ask_edit(&mut self, live: String) {
        let needs_answer = self.state.quick_ask.is_streaming
            || self.standalone_save.is_some()
            || self.standalone_save_failed;
        let window_id = self.state.window_id;
        let quick_ask = &mut self.state.quick_ask;
        quick_ask.prompt = live;
        if !needs_answer && !quick_ask.was_asked(&quick_ask.prompt) {
            quick_ask.archive_and_clear_answer(window_id);
        }
    }

    pub(super) fn sync_live_input_values(&mut self, cx: &mut Context<Self>) {
        // Commands and removed attachments can empty the composer without a text change event.
        self.drop_draft_model_if_composer_empty(cx);
        let live_sidebar = self.sidebar_search_input.read(cx).value();
        if live_sidebar.as_ref() != self.state.sidebar_search_query.as_str() {
            let query = live_sidebar.to_string();
            self.state.set_sidebar_search_query(query);
        }
        if self.state.in_chat_find_open
            && let Some(find_input) = &self.in_chat_find_input
        {
            let live = find_input.read(cx).value().to_string();
            if live != self.state.in_chat_find_query {
                self.apply_in_chat_find_query_change(live, cx);
            }
        }
        if self.state.quick_ask_open
            && let Some(qa_input) = &self.quick_ask_input
        {
            let live = qa_input.read(cx).value().to_string();
            if live != self.state.quick_ask.prompt {
                self.apply_quick_ask_edit(live);
            }
        }
        if self.state.inspector_system_prompt_open {
            self.sync_system_prompt_from_editor(cx);
        }
        self.watch_composer_attachments(cx);
        // Sync slash menu visibility when composer value changes programmatically (e.g. tests)
        if self.state.mode == AppMode::Chat {
            self.composer_turn
                .sync(self.composer_input.read(cx).text(), &self.state);
            if self.state.slash_menu_open
                && !self.state.quick_ask_open
                && self
                    .state
                    .filtered_slash_menu_items(&self.composer_turn.draft)
                    .is_empty()
            {
                self.state.slash_menu_open = false;
                self.state.slash_menu_selected = 0;
            }
        }
    }

    fn move_sidebar_focus(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.state.move_sidebar_focus(forward);
        self.reveal_sidebar_focus(cx);
    }

    pub(super) fn extend_sidebar_selection(
        &mut self,
        forward: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.state.extend_sidebar_selection(forward) {
            return false;
        }
        self.reveal_sidebar_focus(cx);
        true
    }

    /// Scrolls the focused sidebar row into view. A row that is in full view does not move.
    pub(super) fn reveal_sidebar_focus(&mut self, cx: &mut Context<Self>) {
        let row_count = self.state.sidebar_display_rows().len();
        self.sync_sidebar_list_state(row_count);
        if let Some(display_ix) = self.state.sidebar_focus_display_row() {
            let viewport = self.sidebar_list_state.viewport_bounds();
            match self.sidebar_list_state.bounds_for_item(display_ix) {
                Some(row) if row.top() >= viewport.top() && row.bottom() <= viewport.bottom() => {}
                Some(_) => self.sidebar_list_state.scroll_to_reveal_item(display_ix),
                None => self.sidebar_list_state.scroll_to(ListOffset {
                    item_ix: display_ix,
                    offset_in_item: px(0.),
                }),
            }
        }
        cx.notify();
    }

    /// Renames the currently focused sidebar folder or chat if sidebar rows are active.
    pub(super) fn try_rename_focused_sidebar_target(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.state.mode != AppMode::Chat || self.state.sidebar_collapsed {
            return false;
        }
        let sidebar_inline_input_focused =
            self.rename_input
                .as_ref()
                .is_some_and(|input| input.read(cx).focus_handle(cx).contains_focused(window, cx))
                || self.new_folder_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                })
                || self.tag_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                });
        let sidebar_rows_active = !sidebar_inline_input_focused
            && (self.focus_handle.is_focused(window) || self.sidebar_list_focus.is_focused(window));
        if !sidebar_rows_active {
            return false;
        }
        let Some(target) = self.state.visible_sidebar_focus() else {
            return false;
        };
        // The list draws only visible rows, and the input has to be drawn to receive keys.
        self.reveal_sidebar_focus(cx);
        self.begin_sidebar_rename(target, window, cx);
        true
    }

    /// Handles Left and Right on the focused sidebar row. Returns `false` if there was nothing to
    /// close, open or move to.
    fn step_sidebar_tree(&mut self, expand: bool, cx: &mut Context<Self>) -> bool {
        let before = self.state.visible_sidebar_focus();
        if matches!(before, Some(SidebarFocusTarget::Folder(_))) {
            // Before the folder toggles: that drops the measured row heights, and without them
            // the list would scroll the folder to its top even if it was in full view.
            self.reveal_sidebar_focus(cx);
        }
        if !self.state.step_sidebar_tree(expand) {
            return false;
        }
        if self.state.visible_sidebar_focus() == before {
            cx.notify();
        } else {
            self.reveal_sidebar_focus(cx);
        }
        true
    }

    /// Moves focus to the sidebar list when the sidebar is expanded, or falls back to the root
    /// focus handle when the sidebar is collapsed so focus never targets an unmounted handle.
    fn focus_sidebar_list_or_root(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.sidebar_collapsed {
            self.focus_handle.focus(window, cx);
        } else {
            self.sidebar_list_focus.focus(window, cx);
        }
    }

    /// Closes the action tray under a sidebar row and gives the focus back to the list. The
    /// focused tray button is no longer drawn, and without a drawn focus target no key would
    /// reach this view.
    pub(crate) fn close_sidebar_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.active_thread_menu_id = None;
        self.state.tagging_conversation_id = None;
        self.focus_sidebar_list_or_root(window, cx);
    }

    /// Opens the focused conversation or toggles the focused folder. Returns `false` if the
    /// focused row is no longer listed, so that Enter never acts on another one.
    fn activate_sidebar_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let conv_id = match self.state.visible_sidebar_focus() {
            Some(SidebarFocusTarget::Conversation(id)) => id,
            Some(SidebarFocusTarget::Folder(id)) => {
                self.state.toggle_sidebar_folder(id);
                cx.notify();
                return true;
            }
            None => return false,
        };
        self.state.mode = AppMode::Chat;
        if self.state.active_tree.as_ref().map(|t| t.conversation().id) != Some(conv_id) {
            self.state.highlighted_message_id = None;
        }
        self.discard_dictation_when_leaving_chat(Some(conv_id));
        self.emit_navigation(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        // A held key would send the draft that the composer shows.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.focus_composer(window, cx);
        cx.notify();
        true
    }

    /// Opens the action tray of the focused conversation and moves the focus into it.
    fn open_focused_sidebar_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(SidebarFocusTarget::Conversation(id)) = self.state.visible_sidebar_focus() else {
            return false;
        };
        self.state.active_thread_menu_id = Some(id);
        self.reveal_sidebar_focus(cx);
        self.sidebar_tray_focus.focus(window, cx);
        true
    }

    /// Reorders or indents/outdents the focused sidebar folder when keyboard focus is on the
    /// sidebar list rather than an inline editor. Invoked by the `MoveFolderUp`,
    /// `MoveFolderDown`, `IndentFolder`, and `OutdentFolder` GPUI actions.
    pub(super) fn try_move_focused_folder(
        &mut self,
        direction: crate::state::FolderKeyboardMove,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.chat_shortcuts_enabled() || self.state.sidebar_collapsed {
            return false;
        }
        let sidebar_inline_input_focused =
            self.rename_input
                .as_ref()
                .is_some_and(|input| input.read(cx).focus_handle(cx).contains_focused(window, cx))
                || self.new_folder_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                })
                || self.tag_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                });
        let sidebar_rows_active =
            !sidebar_inline_input_focused && self.sidebar_list_focus.contains_focused(window, cx);
        if !sidebar_rows_active {
            return false;
        }
        self.move_focused_folder_from_palette(direction, cx)
    }

    /// Reorders or indents/outdents the currently focused sidebar folder without requiring the
    /// sidebar list to hold keyboard focus (used when invoked from the Command Palette).
    pub(super) fn move_focused_folder_from_palette(
        &mut self,
        direction: crate::state::FolderKeyboardMove,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.chat_shortcuts_enabled() || self.state.sidebar_collapsed {
            return false;
        }
        let Some(SidebarFocusTarget::Folder(folder_id)) = self.state.visible_sidebar_focus() else {
            return false;
        };
        let Some(cmd) = self.state.move_folder_keyboard(folder_id, direction) else {
            return false;
        };
        self.emit_command(cmd);
        self.reveal_sidebar_focus(cx);
        true
    }

    pub(super) fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if ApprovalKeyGuard::current(cx).press_is_swallowed() {
            // The keystroke interceptor stops this key, but GPUI still shows it to one listener.
            cx.stop_propagation();
            return;
        }
        let plain = !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && !ks.modifiers.shift;
        if self.state.recording_global_shortcut {
            if self.state.mode != AppMode::Settings
                || self.state.settings_tab != SettingsTab::Keybindings
            {
                self.state.recording_global_shortcut = false;
            } else {
                let key = ks.key.as_str();
                if plain && key == "escape" {
                    self.state.recording_global_shortcut = false;
                    self.state.announce_keybinding_recording_canceled();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if matches!(
                    key,
                    "control" | "alt" | "shift" | "platform" | "super" | "meta"
                ) {
                    cx.stop_propagation();
                    return;
                }
                if let Some(problem) = unrecordable_key(ks, window.modifiers()) {
                    self.state.recording_global_shortcut = false;
                    self.state.announce_global_shortcut_conflict(&problem);
                    self.state.global_shortcut_conflict = Some(problem);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let mut parts: Vec<String> = Vec::with_capacity(5);
                if ks.modifiers.control {
                    parts.push("Ctrl".to_owned());
                }
                if ks.modifiers.alt {
                    parts.push("Alt".to_owned());
                }
                if ks.modifiers.shift {
                    parts.push("Shift".to_owned());
                }
                if ks.modifiers.platform {
                    parts.push("Super".to_owned());
                }
                parts.push(key.to_owned());
                let raw = parts.join("+");
                self.apply_global_shortcut_rebind(&raw, cx);
                cx.stop_propagation();
                return;
            }
        }
        if let Some(target_action) = self.state.recording_in_app_action.clone() {
            if self.state.mode != AppMode::Settings
                || self.state.settings_tab != SettingsTab::Keybindings
            {
                self.state.recording_in_app_action = None;
            } else {
                let key = ks.key.as_str();
                if plain && key == "escape" {
                    self.state.recording_in_app_action = None;
                    self.state.announce_keybinding_recording_canceled();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if matches!(
                    key,
                    "control" | "alt" | "shift" | "platform" | "super" | "meta" | "function"
                ) {
                    cx.stop_propagation();
                    return;
                }
                self.apply_in_app_shortcut_rebind(&target_action, ks, window.modifiers(), cx);
                cx.stop_propagation();
                return;
            }
        }
        let key = ks.key.as_str();
        // The usual shortcut for a context menu, next to the Menu key.
        let shift_f10 = key == "f10"
            && ks.modifiers.shift
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt;
        let shift_vertical_arrow = matches!(key, "up" | "down")
            && ks.modifiers.shift
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt;
        if !plain && !shift_f10 && !shift_vertical_arrow {
            return;
        }

        if !self.state.pending_open_confirm.is_empty() {
            if plain && key == "escape" {
                self.cancel_open_confirm(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.state.pending_delete.is_some() {
            if plain && key == "escape" {
                self.cancel_pending_delete(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.is_folder_editor_on_top() {
            if plain && key == "escape" {
                self.dismiss_folder_editor(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.state.keyboard_cheatsheet_open {
            if plain && key == "escape" {
                self.close_keyboard_cheatsheet(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.state.notification_history_open {
            if plain {
                self.handle_notification_history_key(key, window, cx);
            }
            return;
        }

        if self.state.model_picker_target.is_some() {
            if plain {
                match key {
                    "down" => {
                        self.move_model_picker_selection(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        self.move_model_picker_selection(-1, cx);
                        cx.stop_propagation();
                    }
                    "enter" => {
                        self.apply_selected_model_picker_option(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "escape" => {
                        self.close_model_picker(window, cx);
                        self.restore_dialog_overlay_origin(window, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    _ => {}
                }
            }
            return;
        }

        if self.state.command_palette_open {
            if plain {
                match key {
                    "down" => {
                        self.state.command_palette_no_match_feedback = false;
                        self.move_palette_selection(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        self.state.command_palette_no_match_feedback = false;
                        self.move_palette_selection(-1, cx);
                        cx.stop_propagation();
                    }
                    "enter" => {
                        self.execute_selected_palette_entry(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "escape" => {
                        self.close_command_palette(window, cx);
                        self.restore_dialog_overlay_origin(window, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    _ if (matches!(key, "backspace" | "delete") || ks.key_char.is_some())
                        && self.state.command_palette_no_match_feedback =>
                    {
                        self.state.command_palette_no_match_feedback = false;
                        cx.notify();
                    }
                    _ => {}
                }
            }
            return;
        }

        if self.state.global_search_open {
            if plain {
                match key {
                    "down" => {
                        self.move_global_search_selection(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        self.move_global_search_selection(-1, cx);
                        cx.stop_propagation();
                    }
                    // Enter on a focused filter pill activates that pill, not the selected hit.
                    "enter" if !self.is_global_search_filter_focused(window, cx) => {
                        if !self.state.displayed_search_hits().is_empty() {
                            self.open_selected_global_search_hit(window, cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    }
                    "escape" => {
                        self.state.global_search_open = false;
                        self.restore_dialog_overlay_origin(window, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    _ => {}
                }
            }
            return;
        }

        // The standalone window always shows the card, even after "Open in Arena" clears
        // `quick_ask_open`.
        if self.state.quick_ask_open || self.state.standalone_quick_ask {
            if plain {
                let input_focused = self
                    .quick_ask_input
                    .as_ref()
                    .is_some_and(|i| i.read(cx).focus_handle(cx).is_focused(window));
                match key {
                    "up" if self.state.quick_ask.history_open => {
                        self.state.quick_ask.history_selected =
                            self.state.quick_ask.history_selected.saturating_sub(1);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "down" if self.state.quick_ask.history_open => {
                        if let Some(last) = self.state.quick_ask.history.len().checked_sub(1) {
                            self.state.quick_ask.history_selected =
                                (self.state.quick_ask.history_selected + 1).min(last);
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "enter" if self.state.quick_ask.history_open => {
                        if let Some(entry_id) = self
                            .state
                            .quick_ask
                            .history
                            .get(self.state.quick_ask.history_selected)
                            .map(|entry| entry.id)
                        {
                            self.recall_quick_ask_history(entry_id, window, cx);
                        }
                        cx.stop_propagation();
                    }
                    "up" if input_focused
                        && !self.state.quick_ask.model_picker_open
                        && self.state.quick_ask.question_on_screen().is_none()
                        && let Some(front) = self.state.quick_ask.history.front()
                        && self.quick_ask_input.as_ref().is_some_and(|input| {
                            let val = input.read(cx).value();
                            val.trim().is_empty() || val.as_ref() == front.prompt.as_str()
                        }) =>
                    {
                        let entry_id = front.id;
                        self.recall_quick_ask_history(entry_id, window, cx);
                        cx.stop_propagation();
                    }
                    "enter" if input_focused => {
                        self.submit_quick_ask(window, cx);
                        cx.stop_propagation();
                    }
                    "escape" => {
                        if self.dismiss_quick_ask_transient(window, cx) {
                            window.prevent_default();
                        } else {
                            self.dismiss_quick_ask(window, cx);
                        }
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
            return;
        }

        if self.state.in_chat_find_open && plain && key == "escape" {
            self.close_in_chat_find(window, cx);
            cx.stop_propagation();
            return;
        }

        if self.state.mode == AppMode::Chat && plain && key == "escape" {
            if self.state.active_thread_menu_id.is_some()
                || self.state.creating_folder
                || self.state.renaming_folder_id.is_some()
                || self.state.renaming_conversation_id.is_some()
                || self.state.tagging_conversation_id.is_some()
            {
                let was_creating_folder = self.state.creating_folder;
                self.state.active_thread_menu_id = None;
                self.state.creating_folder = false;
                self.state.renaming_folder_id = None;
                self.state.renaming_conversation_id = None;
                self.state.tagging_conversation_id = None;
                if was_creating_folder {
                    self.state.bump_sidebar_generation();
                }
                self.focus_sidebar_list_or_root(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.state.bulk_move_picker_open {
                self.state.bulk_move_picker_open = false;
                self.focus_sidebar_list_or_root(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if !self.state.selected_conversation_ids.is_empty()
                && !self.state.slash_menu_open
                && !self.state.mention_menu_open
                && !self.state.context_budget_popover_open
                && self.state.preview_attachment_id.is_none()
            {
                self.state.clear_conversation_selection();
                self.focus_sidebar_list_or_root(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.state.editing_message_id.is_some() && !self.state.slash_menu_open {
                self.cancel_edit_and_branch(window, cx);
                cx.stop_propagation();
                return;
            }
        }

        if self.state.mode == AppMode::Chat && !self.state.sidebar_collapsed {
            let sidebar_inline_input_focused =
                self.rename_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                }) || self.new_folder_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                }) || self.tag_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                });
            // Keys that also edit text act on the focused row only while no input has the focus.
            let sidebar_rows_active =
                self.focus_handle.is_focused(window) || self.sidebar_list_focus.is_focused(window);
            let sidebar_list_active = sidebar_rows_active
                || self
                    .sidebar_search_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
            let sidebar_any_focused = !sidebar_inline_input_focused
                && (sidebar_list_active || self.sidebar_list_focus.contains_focused(window, cx));
            if sidebar_any_focused {
                match key {
                    "down" if shift_vertical_arrow => {
                        if sidebar_rows_active && self.extend_sidebar_selection(true, cx) {
                            cx.stop_propagation();
                        }
                    }
                    "up" if shift_vertical_arrow => {
                        if sidebar_rows_active && self.extend_sidebar_selection(false, cx) {
                            cx.stop_propagation();
                        }
                    }
                    "down" if plain => {
                        if !sidebar_list_active {
                            self.sidebar_list_focus.focus(window, cx);
                        }
                        self.move_sidebar_focus(true, cx);
                        cx.stop_propagation();
                    }
                    "up" if plain => {
                        if !sidebar_list_active {
                            self.sidebar_list_focus.focus(window, cx);
                        }
                        self.move_sidebar_focus(false, cx);
                        cx.stop_propagation();
                    }
                    "space" if plain && sidebar_rows_active && !event.is_held => {
                        if let Some(SidebarFocusTarget::Conversation(id)) =
                            self.state.visible_sidebar_focus()
                        {
                            self.state.toggle_select_conversation(id);
                            self.reveal_sidebar_focus(cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    }
                    // Not while it is held, or a folder would open and close with every repeat.
                    "enter"
                        if plain
                            && sidebar_list_active
                            && !event.is_held
                            && self.activate_sidebar_focus(window, cx) =>
                    {
                        cx.stop_propagation();
                    }
                    "left" | "right"
                        if plain
                            && sidebar_rows_active
                            && self.step_sidebar_tree(key == "right", cx) =>
                    {
                        cx.stop_propagation();
                    }
                    "f2" if plain && sidebar_rows_active => {
                        if self.try_rename_focused_sidebar_target(window, cx) {
                            cx.stop_propagation();
                        }
                    }
                    "menu" | "f10"
                        if ((key == "menu" && plain) || shift_f10)
                            && sidebar_rows_active
                            && self.open_focused_sidebar_tray(window, cx) =>
                    {
                        cx.stop_propagation();
                    }
                    "delete" | "backspace" if plain && sidebar_rows_active && !event.is_held => {
                        if let Some(SidebarFocusTarget::Conversation(id)) =
                            self.state.visible_sidebar_focus()
                        {
                            self.reveal_sidebar_focus(cx);
                            self.request_delete_conversation(id, window, cx);
                            cx.stop_propagation();
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Why the pressed key cannot be a global shortcut, if it cannot.
///
/// GPUI reports the character that a key types, not the key. When Shift changes
/// that character, GPUI also leaves Shift out, so `Alt+Shift+7` arrives as
/// `Alt+/` on a German keyboard. Only `held`, the modifiers that the window saw
/// go down, still shows that Shift was part of the shortcut.
fn unrecordable_key(keystroke: &Keystroke, held: Modifiers) -> Option<String> {
    let key = &keystroke.key;
    if held.shift && !keystroke.modifiers.shift {
        return Some(format!(
            "On this keyboard layout, Shift turns the key into '{key}', and Shale cannot tell which key that is. Leave out Shift, or use Shift with a letter or a function key."
        ));
    }
    KeyCode::parse_token(key).is_none().then(|| {
        format!(
            "Shale cannot use '{key}' for a global shortcut. Choose a letter, a digit, a function key, or a key such as Space or Home."
        )
    })
}
