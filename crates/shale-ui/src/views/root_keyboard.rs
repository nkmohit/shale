//! Global keyboard capture handler, sidebar keyboard navigation, live input sync, and preset hotkeys.

use gpui_kit::{Context, Focusable as _, KeyDownEvent, ListOffset, Window, px};
use shale_core::AppCommand;

use crate::state::{AppMode, SettingsTab};

use super::ShaleRootView;

impl ShaleRootView {
    pub(super) fn sync_live_input_values(&mut self, cx: &mut Context<Self>) {
        let live_sidebar = self.sidebar_search_input.read(cx).value();
        if live_sidebar.as_ref() != self.state.sidebar_search_query.as_str() {
            self.state.sidebar_search_query = live_sidebar.to_string();
            self.state.bump_sidebar_generation();
        }
        if self.state.in_chat_find_open {
            let live = self.in_chat_find_input.read(cx).value().to_string();
            if live != self.state.in_chat_find_query {
                self.apply_in_chat_find_query_change(live, cx);
            }
        }
        if self.state.quick_ask_open {
            let live = self.quick_ask_input.read(cx).value().to_string();
            if live != self.state.quick_ask.prompt {
                self.state.quick_ask.prompt = live;
                if !self.state.quick_ask.is_streaming
                    && self
                        .state
                        .quick_ask
                        .answered_prompt
                        .as_deref()
                        .map(str::trim)
                        != Some(self.state.quick_ask.prompt.trim())
                {
                    self.state.quick_ask.clear_answer();
                }
            }
        }
        if self.state.inspector_system_prompt_open {
            let live_sys = self.inspector_system_prompt_input.read(cx).value();
            let desired = if live_sys.trim().is_empty() {
                None
            } else {
                Some(live_sys.to_string())
            };
            if self.state.model_params.system_prompt != desired {
                self.state.model_params.system_prompt = desired;
            }
        }
        // Sync slash menu visibility when composer value changes programmatically (e.g. tests)
        if self.state.mode == AppMode::Chat && !self.state.quick_ask_open {
            let draft = self.composer_input.read(cx).value();
            let slash_matches = self.state.filtered_slash_menu_items(&draft);
            if slash_matches.is_empty() && self.state.slash_menu_open {
                self.state.slash_menu_open = false;
                self.state.slash_menu_selected = 0;
            }
        }
    }

    pub(super) fn move_sidebar_focus(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible = self.state.visible_sidebar_conversation_ids();
        if visible.is_empty() {
            self.state.sidebar_focused_index = None;
            return;
        }
        let len = visible.len() as isize;
        let next = match self.state.sidebar_focused_index {
            Some(cur) => ((cur.min(visible.len() - 1) as isize) + delta).rem_euclid(len) as usize,
            None => {
                let active_pos = self
                    .state
                    .active_tree
                    .as_ref()
                    .and_then(|t| visible.iter().position(|id| *id == t.conversation().id));
                match active_pos {
                    Some(pos) => ((pos as isize) + delta).rem_euclid(len) as usize,
                    None if delta >= 0 => 0,
                    None => visible.len() - 1,
                }
            }
        };
        self.state.sidebar_focused_index = Some(next);
        let row_count = self.state.sidebar_display_rows().len();
        self.sync_sidebar_list_state(row_count);
        if let Some(display_ix) = self.state.sidebar_display_row_for_flat_index(next) {
            if self
                .sidebar_list_state
                .bounds_for_item(display_ix)
                .is_some()
            {
                self.sidebar_list_state.scroll_to_reveal_item(display_ix);
            } else {
                self.sidebar_list_state.scroll_to(ListOffset {
                    item_ix: display_ix,
                    offset_in_item: px(0.),
                });
            }
        }
        cx.notify();
    }

    pub(super) fn open_focused_sidebar_thread(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(focused_idx) = self.state.sidebar_focused_index else {
            return false;
        };
        let visible = self.state.visible_sidebar_conversation_ids();
        let Some(&conv_id) = visible.get(focused_idx) else {
            return false;
        };
        self.state.mode = AppMode::Chat;
        if self.state.active_tree.as_ref().map(|t| t.conversation().id) != Some(conv_id) {
            self.state.highlighted_message_id = None;
            self.active_prompt_vars = None;
        }
        self.emit_command(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        cx.notify();
        true
    }

    pub(super) fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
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
        if !plain {
            return;
        }
        let key = ks.key.as_str();

        if self.state.keyboard_cheatsheet_open {
            if key == "escape" {
                self.state.keyboard_cheatsheet_open = false;
                self.focus_handle.focus(window, cx);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        if self.state.model_picker_target.is_some() {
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
                    cx.stop_propagation();
                }
                "escape" => {
                    self.close_model_picker(window, cx);
                    self.focus_handle.focus(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        if self.state.command_palette_open {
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
                    cx.stop_propagation();
                }
                "escape" => {
                    self.close_command_palette(window, cx);
                    self.focus_handle.focus(window, cx);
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
            return;
        }

        if self.state.global_search_open {
            match key {
                "down" => {
                    self.move_global_search_selection(1, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    self.move_global_search_selection(-1, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    if !self.state.filtered_search_hits().is_empty() {
                        self.open_selected_global_search_hit(window, cx);
                        cx.stop_propagation();
                    }
                }
                "escape" => {
                    self.state.global_search_open = false;
                    self.focus_handle.focus(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        if self.state.quick_ask_open {
            match key {
                "enter"
                    if self
                        .quick_ask_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window) =>
                {
                    self.submit_quick_ask(window, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    if self.state.quick_ask.model_picker_open {
                        self.state.quick_ask.model_picker_open = false;
                        self.quick_ask_input
                            .update(cx, |input, cx| input.focus(window, cx));
                        window.prevent_default();
                        cx.notify();
                    } else {
                        self.dismiss_quick_ask(window, cx);
                    }
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        if self.state.in_chat_find_open && key == "escape" {
            self.close_in_chat_find(window, cx);
            cx.stop_propagation();
            return;
        }

        if self.state.mode == AppMode::Chat && key == "escape" {
            if self.state.active_thread_menu_id.is_some()
                || self.state.creating_folder
                || self.state.renaming_folder_id.is_some()
                || self.state.renaming_conversation_id.is_some()
            {
                let was_creating_folder = self.state.creating_folder;
                self.state.active_thread_menu_id = None;
                self.state.creating_folder = false;
                self.state.renaming_folder_id = None;
                self.state.renaming_conversation_id = None;
                if was_creating_folder {
                    self.state.bump_sidebar_generation();
                }
                self.sidebar_list_focus.focus(window, cx);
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
            let sidebar_inline_input_focused = self
                .rename_input
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx)
                || self
                    .new_folder_input
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx);
            let sidebar_list_active = self.focus_handle.is_focused(window)
                || self.sidebar_list_focus.is_focused(window)
                || self
                    .sidebar_search_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
            let sidebar_any_focused = !sidebar_inline_input_focused
                && (sidebar_list_active || self.sidebar_list_focus.contains_focused(window, cx));
            if sidebar_any_focused {
                match key {
                    "down" => {
                        if !sidebar_list_active {
                            self.sidebar_list_focus.focus(window, cx);
                        }
                        self.move_sidebar_focus(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        if !sidebar_list_active {
                            self.sidebar_list_focus.focus(window, cx);
                        }
                        self.move_sidebar_focus(-1, cx);
                        cx.stop_propagation();
                    }
                    "enter"
                        if sidebar_list_active
                            && self.state.sidebar_focused_index.is_some()
                            && self.open_focused_sidebar_thread(cx) =>
                    {
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
        }
    }

    pub(crate) fn cancel_edit_and_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.editing_message_id = None;
        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn select_preset_hotkey(
        &mut self,
        slot: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(preset_id) = self.state.select_preset_slot(slot) {
            self.sync_model_param_widgets(window, cx);
            self.emit_command(AppCommand::SelectPreset { preset_id });
            self.persist_preferences();
            cx.notify();
        }
    }
}
