//! Preferences of the user: saving them, theme, text sizes, focus rings, send key and global
//! shortcut.

use gpui_kit::{Context, Window};
use shale_core::{AppCommand, NotificationLevel, ShaleThemeTokens, ThemeAppearance, UiLocale};

use crate::i18n::Translate as _;
use crate::state::SendMode;
use crate::theme::{
    apply_shale_theme_with_typography, apply_typography_settings, builtin_all_themes,
    is_high_contrast_theme_name,
};

use super::{PREFERENCE_SAVE_DELAY, ShaleRootView};

impl ShaleRootView {
    /// Saves the current sanitized workspace preferences, or only the change when this window
    /// does not know the stored ones yet.
    pub(crate) fn persist_preferences(&mut self) {
        let command = self.state.save_preferences_command();
        self.emit_command(command);
    }

    /// Saves the monthly budget settings after the user changed one of them.
    pub(crate) fn persist_budget(&mut self) {
        if self.state.awaits_stored_preferences() {
            // The budget command would send defaults for the settings that did not change.
            self.persist_preferences();
            return;
        }
        self.emit_command(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: self.state.monthly_budget_usd,
            warning_pct: Some(self.state.budget_warning_pct),
            confirm_over_budget: Some(self.state.confirm_over_budget_send),
        });
    }

    /// Changes one preference and saves it at once, without touching what other windows saved.
    pub(crate) fn change_preference(
        &mut self,
        change: shale_core::PreferenceChange,
        cx: &mut Context<Self>,
    ) {
        self.state.change_preference(change);
        self.send_preference_changes();
        cx.notify();
    }

    /// Changes one preference and saves it once the user stops typing.
    pub(super) fn change_preference_after_pause(
        &mut self,
        change: shale_core::PreferenceChange,
        cx: &mut Context<Self>,
    ) {
        self.state.change_preference(change);
        self.preference_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PREFERENCE_SAVE_DELAY).await;
            // An error means the view is gone, and it sent its changes when it was dropped.
            let _ = this.update(cx, |view, _| view.send_preference_changes());
        }));
    }

    /// Emits [`AppCommand::ChangePreference`] for every change that still waits to be saved.
    pub(super) fn send_preference_changes(&mut self) {
        for change in self.state.take_unsent_preference_changes() {
            self.emit_command(AppCommand::ChangePreference { change });
        }
        // A prompt written in an open chat is saved with that chat.
        self.bind_edited_conversation();
    }

    /// Copies the inspector's system prompt editor into the state and saves a real edit.
    pub(super) fn sync_system_prompt_from_editor(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.inspector_system_prompt_input else {
            return;
        };
        let text = input.read(cx).value();
        let prompt = (!text.trim().is_empty()).then(|| text.to_string());
        if self.state.model_params.system_prompt == prompt {
            return;
        }
        // With no prompt of its own, the editor shows the active preset's. Opening it must
        // not store that text as if the user had typed it.
        let shows_inherited_prompt = self.state.active_tree.is_none()
            && self.state.model_params.system_prompt.is_none()
            && self
                .state
                .active_preset()
                .is_some_and(|preset| preset.system_prompt == text.as_ref());
        if shows_inherited_prompt {
            self.state.model_params.system_prompt = prompt;
        } else {
            self.change_preference_after_pause(
                shale_core::PreferenceChange::SystemPrompt(prompt),
                cx,
            );
        }
    }

    /// Text of the inspector's Max tokens field for the stored value.
    pub(super) fn max_tokens_text(&self) -> String {
        self.state
            .model_params
            .max_tokens
            .map(|limit| limit.to_string())
            .unwrap_or_default()
    }

    pub(super) fn warn_invalid_max_tokens(&mut self, cx: &mut Context<Self>) {
        self.state.push_notification(
            NotificationLevel::Warning,
            "Invalid max tokens",
            "Max tokens must be a positive integer (or leave blank).",
        );
        cx.notify();
    }

    /// Validates a new global Quick Ask shortcut and requests it with
    /// [`AppCommand::RebindGlobalShortcut`], or surfaces a conflict banner.
    ///
    /// The saved shortcut stays as it is until the engine reports the new one in
    /// [`CoreEvent::PreferencesLoaded`]. The system may still reject it, and any
    /// preference save meanwhile must not store a shortcut that does not work.
    pub(crate) fn apply_global_shortcut_rebind(&mut self, raw: &str, cx: &mut Context<Self>) {
        self.state.recording_global_shortcut = false;
        match self.state.validate_global_shortcut(raw) {
            Ok(canonical) => {
                self.state.global_shortcut_conflict = None;
                let display = crate::state::format_global_shortcut_display(&canonical);
                self.state.announce_global_shortcut_saved(&display);
                self.emit_command(AppCommand::RebindGlobalShortcut {
                    shortcut: canonical,
                });
            }
            Err(conflict) => {
                self.state.announce_global_shortcut_conflict(&conflict);
                self.state.global_shortcut_conflict = Some(conflict);
            }
        }
        cx.notify();
    }

    /// Rebuilds the live GPUI keymap from defaults, `keymap.json`, and `AppPreferences::keybindings`.
    /// Surfaces any invalid entries via warning notifications (deduplicated) and notifies the host
    /// global hotkey daemon of the active in-app shortcut set.
    pub(crate) fn apply_in_app_keybindings(&mut self, cx: &mut Context<Self>) {
        let merged = self.state.effective_keybindings();
        let issues = crate::actions::apply_keybindings(cx, &merged);
        if let Some(cb) = &self.on_in_app_shortcuts_changed {
            cb(crate::actions::in_app_shortcuts_from_keymap(cx));
        }
        let messages: Vec<String> = issues.into_iter().map(|i| i.message).collect();
        if !messages.is_empty() && messages != self.state.last_keymap_issues {
            for message in &messages {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Invalid keybinding override",
                    message.clone(),
                );
            }
        }
        self.state.last_keymap_issues = messages;
    }

    /// Records a new in-app keystroke for `action_name`, checking for conflicts against both other
    /// in-app actions and the active global Quick Ask hotkey.
    pub(crate) fn apply_in_app_shortcut_rebind(
        &mut self,
        action_name: &str,
        keystroke: &gpui_kit::Keystroke,
        held: gpui_kit::Modifiers,
        cx: &mut Context<Self>,
    ) {
        self.state.recording_in_app_action = None;
        if let Some(problem) = crate::actions::unrecordable_in_app_key(keystroke, held) {
            self.state.announce_in_app_shortcut_conflict(&problem);
            self.state.in_app_shortcut_conflict = Some(problem);
            cx.notify();
            return;
        }
        let token = crate::actions::keystroke_to_token(keystroke);
        if let Some(conflict) = crate::actions::detect_in_app_shortcut_conflict(
            cx,
            action_name,
            keystroke,
            &self.state.global_quick_ask_shortcut,
        ) {
            self.state.announce_in_app_shortcut_conflict(&conflict);
            self.state.in_app_shortcut_conflict = Some(conflict);
            cx.notify();
            return;
        }
        self.state.in_app_shortcut_conflict = None;
        crate::actions::clear_action_unbinds(
            &mut self.state.keybindings,
            &self.state.file_keybindings,
            action_name,
        );
        crate::actions::clear_keystroke_unbind_for_action(
            &mut self.state.keybindings,
            &self.state.file_keybindings,
            action_name,
            &token,
        );
        shale_core::shortcut::set_action_keybinding(
            &mut self.state.keybindings,
            crate::actions::override_context_for_action(action_name),
            action_name,
            &token,
        );
        self.apply_in_app_keybindings(cx);
        self.persist_preferences();
        let action_label = crate::actions::display_label_for_action_name(action_name);
        let shortcut_label = crate::actions::format_keystroke(&token, cfg!(target_os = "macos"));
        self.state
            .announce_in_app_shortcut_saved(&action_label, &shortcut_label);
        cx.notify();
    }

    /// Unbinds a single in-app action in user preferences using an action-targeted unbind.
    pub(crate) fn unbind_in_app_shortcut(&mut self, action_name: &str, cx: &mut Context<Self>) {
        self.state.recording_in_app_action = None;
        self.state.in_app_shortcut_conflict = None;
        crate::actions::unbind_action_in_overrides(
            &mut self.state.keybindings,
            &self.state.file_keybindings,
            action_name,
        );
        self.apply_in_app_keybindings(cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Resets a single in-app action back to its `keymap.json` or built-in default binding.
    pub(crate) fn reset_in_app_shortcut(&mut self, action_name: &str, cx: &mut Context<Self>) {
        self.state.recording_in_app_action = None;
        for (_, ks) in
            crate::actions::underlying_action_bindings(&self.state.file_keybindings, action_name)
        {
            if let Some(conflict) = crate::actions::detect_in_app_shortcut_conflict(
                cx,
                action_name,
                &ks,
                &self.state.global_quick_ask_shortcut,
            ) {
                self.state.announce_in_app_shortcut_conflict(&conflict);
                self.state.in_app_shortcut_conflict = Some(conflict);
                cx.notify();
                return;
            }
        }
        self.state.in_app_shortcut_conflict = None;
        shale_core::shortcut::reset_action_keybinding(&mut self.state.keybindings, action_name);
        crate::actions::clear_action_unbinds(
            &mut self.state.keybindings,
            &self.state.file_keybindings,
            action_name,
        );
        self.apply_in_app_keybindings(cx);
        self.persist_preferences();
        let action_label = crate::actions::display_label_for_action_name(action_name);
        self.state.announce_in_app_shortcut_reset(&action_label);
        cx.notify();
    }

    /// Clears all in-app keybinding overrides saved in preferences.
    pub(crate) fn reset_all_in_app_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.state.recording_in_app_action = None;
        self.state.in_app_shortcut_conflict = None;
        self.state.keybindings.clear();
        self.apply_in_app_keybindings(cx);
        self.persist_preferences();
        self.state.announce_all_in_app_shortcuts_reset();
        cx.notify();
    }

    /// Chooses whether the next launch opens the last chat, and persists preferences.
    pub(crate) fn set_restore_last_conversation(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.restore_last_conversation = enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Requests a fresh probe of the native global hotkey backend / Wayland portal.
    pub(crate) fn refresh_global_hotkey_status(&mut self, cx: &mut Context<Self>) {
        self.emit_command(AppCommand::RefreshGlobalHotkeyStatus);
        cx.notify();
    }

    /// Returns whether reduced motion is active via user preference or OS accessibility settings.
    #[must_use]
    pub(crate) fn is_reduced_motion(&self, cx: &gpui_kit::App) -> bool {
        self.state.reduced_motion || cx.reduce_motion()
    }

    /// Toggles between Shale Dark and Shale Light themes atomically.
    pub fn set_theme_dark(&mut self, dark: bool, cx: &mut Context<Self>) {
        let tokens = if dark {
            crate::theme::shale_dark_tokens()
        } else {
            crate::theme::shale_light_tokens()
        };
        self.apply_named_theme(tokens, cx);
    }

    /// Live-applies any built-in or community/imported [`ShaleThemeTokens`] with active typography.
    /// This is a direct choice of one theme, so Shale stops following the system.
    pub fn apply_named_theme(&mut self, tokens: ShaleThemeTokens, cx: &mut Context<Self>) {
        self.state.theme_follows_system = false;
        self.state.is_dark = tokens.appearance == ThemeAppearance::Dark;
        self.state.active_theme_name = tokens.name.clone();
        apply_shale_theme_with_typography(
            &tokens,
            self.state.ui_font_scale,
            self.state.prose_size_px,
            self.state.code_size_px,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Returns `true` when high-visibility 2px focus rings should be rendered.
    #[must_use]
    pub fn focus_ring_high_visibility(&self) -> bool {
        self.state.always_visible_focus_rings
            || is_high_contrast_theme_name(&self.state.active_theme_name)
    }

    /// Cycles through the built-in themes live.
    pub fn cycle_builtin_theme(&mut self, cx: &mut Context<Self>) {
        let themes = builtin_all_themes();
        if themes.is_empty() {
            return;
        }
        let cur = themes
            .iter()
            .position(|t| t.name == self.state.active_theme_name)
            .unwrap_or(0);
        let next = themes[(cur + 1) % themes.len()].clone();
        let name = next.name.clone();
        self.apply_named_theme(next, cx);
        self.state.push_notification(
            NotificationLevel::Info,
            "Theme switched",
            format!("Active theme: {name}"),
        );
        cx.notify();
    }

    /// Updates UI font size (`12px`–`18px`) and live-applies it to GPUI's global `Theme`.
    pub fn set_ui_font_px(&mut self, px_size: f32, cx: &mut Context<Self>) {
        self.state.set_ui_font_px(px_size);
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates global UI zoom factor (`0.85..=1.40`, i.e. `85%`–`140%`), live-applies
    /// typography scaling, and persists preferences.
    pub fn set_ui_font_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.state.set_ui_font_scale(scale);
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Steps global UI zoom factor by `delta` (`±0.05`), rounding to the nearest `5%`
    /// increment and clamping to `0.85..=1.40`.
    pub fn step_ui_font_scale(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.state.step_ui_font_scale(delta);
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates base prose font size (`12.0..=20.0 px`) live and persists preferences.
    pub fn set_prose_size_px(&mut self, px_size: f32, cx: &mut Context<Self>) {
        self.state.prose_size_px = if px_size.is_finite() {
            px_size.clamp(12.0, 20.0)
        } else {
            14.0
        };
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates base code/monospace font size (`11.0..=18.0 px`) live and persists preferences.
    pub fn set_code_size_px(&mut self, px_size: f32, cx: &mut Context<Self>) {
        self.state.code_size_px = if px_size.is_finite() {
            px_size.clamp(11.0, 18.0)
        } else {
            13.0
        };
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates reading line height (`1.30..=1.90`) live and persists preferences.
    pub fn set_line_height(&mut self, line_height: f32, cx: &mut Context<Self>) {
        self.state.line_height = if line_height.is_finite() {
            (line_height.clamp(1.3, 1.9) * 100.0).round() / 100.0
        } else {
            1.55
        };
        self.persist_preferences();
        cx.notify();
    }

    /// Switches the interface language live and persists preferences.
    pub fn set_language(
        &mut self,
        language: UiLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.language = language;
        self.apply_language(window, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Applies the chosen language to everything that does not read it while
    /// rendering: the labels of the `gpui-kit` components, windows opened later, and
    /// the placeholders of inputs that already exist.
    pub(super) fn apply_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.state.language;
        crate::i18n::set_active_language(l, cx);

        for (input, key) in [
            (Some(&self.sidebar_search_input), "placeholder-search"),
            (self.quick_ask_input.as_ref(), "placeholder-quick-ask"),
            (self.palette_input.as_ref(), "placeholder-palette"),
            (self.model_picker_input.as_ref(), "placeholder-model-filter"),
            (
                self.global_search_input.as_ref(),
                "placeholder-global-search",
            ),
            (self.in_chat_find_input.as_ref(), "placeholder-find"),
            (self.new_folder_input.as_ref(), "placeholder-folder-name"),
            (self.rename_input.as_ref(), "placeholder-rename"),
        ] {
            if let Some(input) = input {
                input.update(cx, |s, cx| s.set_placeholder(l.t(key), window, cx));
            }
        }
        for (input, key) in [
            (Some(&self.composer_input), "placeholder-composer"),
            (
                self.arena_composer_input.as_ref(),
                "placeholder-arena-composer",
            ),
        ] {
            if let Some(input) = input {
                input.update(cx, |s, cx| s.set_placeholder(l.t(key), window, cx));
            }
        }
    }

    /// Toggles Reduced Motion mode live and persists preferences.
    pub fn set_reduced_motion(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.reduced_motion = enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Toggles Always-Visible Focus Rings live and persists preferences.
    pub fn set_always_visible_focus_rings(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.always_visible_focus_rings = enabled;
        crate::theme::set_always_visible_focus_rings_global(enabled, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Updates composer send behavior (`EnterSends` vs `ModEnterSends`) live on both textareas.
    pub fn set_send_mode(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        self.state.send_mode = mode;
        let submit_on_enter = mode == SendMode::EnterSends;
        self.composer_input
            .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        if let Some(arena_input) = &self.arena_composer_input {
            arena_input.update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        }
        self.persist_preferences();
        cx.notify();
    }

    /// Toggles local Knowledge Base RAG retrieval on/off for outgoing messages and persists it.
    pub(crate) fn toggle_knowledge_rag(&mut self, cx: &mut Context<Self>) {
        self.state.knowledge_rag_enabled = !self.state.knowledge_rag_enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Turns a knowledge folder on or off for the open conversation only.
    pub(crate) fn set_knowledge_folder_active(
        &mut self,
        folder_id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(command) = self.state.set_knowledge_folder_active(folder_id, enabled) {
            self.emit_command(command);
        }
        cx.notify();
    }
}
