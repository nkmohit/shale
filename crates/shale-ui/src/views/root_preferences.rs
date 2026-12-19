//! Workspace mode switching, theme/typography controls, pane focus cycling, and provider presets.

use std::collections::HashSet;

use gpui_kit::component::input::InputState;
use gpui_kit::{AppContext as _, Context, Focusable as _, Window};
use shale_core::{
    AppCommand, AssistantPreset, ConversationId, NotificationLevel, ProviderConfig, ProviderId,
    ProviderKind, ShaleThemeTokens, ThemeAppearance,
};

use crate::state::{AppMode, ProviderPreset, SendMode};
use crate::theme::{
    apply_shale_theme_with_typography, apply_typography_settings, builtin_all_themes,
    is_high_contrast_theme_name,
};

use super::{NewWindowCallback, ShaleRootView};

impl ShaleRootView {
    /// Toggles the Inspector panel cleanly across both wide and narrow viewports.
    pub fn toggle_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vw: f32 = window.viewport_size().width.into();
        self.state.toggle_inspector_for_width(vw);
        self.persist_preferences();
        cx.notify();
    }

    /// Switches the active workspace mode (`Chat`, `Arena`, `Settings`).
    pub fn set_mode(&mut self, mode: AppMode, window: &mut Window, cx: &mut Context<Self>) {
        let was_arena = self.state.mode == AppMode::Arena;
        self.close_quick_ask_state(cx);
        self.state.mode = mode;
        self.state.recording_global_shortcut = false;
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        if mode != AppMode::Chat {
            self.active_prompt_vars = None;
            if self.state.in_chat_find_open {
                self.close_in_chat_find_state(cx);
            }
        }
        if mode == AppMode::Arena {
            self.state.sync_default_arena_slots();
            if !was_arena {
                self.bump_arena_entrance_generation();
            }
        }
        cx.notify();
    }

    /// Opens the in-window Quick Ask floating overlay over the current workspace mode,
    /// capturing the previously focused element so dismissing restores focus.
    pub fn open_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.quick_ask_open {
            let qa_fh = self.quick_ask_input.read(cx).focus_handle(cx);
            let palette_fh = self.palette_input.read(cx).focus_handle(cx);
            let search_fh = self.global_search_input.read(cx).focus_handle(cx);
            let picker_fh = self.model_picker_input.read(cx).focus_handle(cx);
            self.quick_ask_previous_focus = window.focused(cx).filter(|fh| {
                fh != &qa_fh && fh != &palette_fh && fh != &search_fh && fh != &picker_fh
            });
        }
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.recording_global_shortcut = false;
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.quick_ask_open = true;
        self.state.quick_ask.model_picker_open = false;
        self.state.sync_quick_ask_model();
        self.quick_ask_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Toggles the in-window Quick Ask floating overlay without altering the underlying mode.
    pub fn toggle_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.dismiss_quick_ask(window, cx);
        } else {
            self.open_quick_ask(window, cx);
        }
    }

    /// Clears Quick Ask overlay state when navigating away to another view or overlay.
    pub(crate) fn close_quick_ask_state(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.cancel_quick_ask(cx);
            self.state.quick_ask.model_picker_open = false;
            self.state.quick_ask_open = false;
        }
        self.quick_ask_previous_focus = None;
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
    pub fn apply_named_theme(&mut self, tokens: ShaleThemeTokens, cx: &mut Context<Self>) {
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

    /// Attaches a multi-window host callback invoked on `Cmd/Ctrl+Shift+N` or "Open in New Window".
    #[must_use]
    pub fn with_new_window_callback(mut self, callback: NewWindowCallback) -> Self {
        self.on_new_window = Some(callback);
        self
    }

    /// Replaces the multi-window host callback after construction.
    pub fn set_new_window_callback(&mut self, callback: NewWindowCallback) {
        self.on_new_window = Some(callback);
    }

    /// Requests opening a new independent workspace window (optionally focused on `conversation_id`).
    pub fn open_new_window(
        &mut self,
        conversation_id: Option<ConversationId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(cb) = &self.on_new_window {
            cb(conversation_id);
        } else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Multi-window unavailable",
                "No window manager callback attached to this view.",
            );
            cx.notify();
        }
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

    /// Cycles keyboard focus across major workspace regions (`F6` / `Shift+F6`):
    /// Sidebar → Thread → Composer → Inspector.
    pub fn cycle_pane_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PaneRegion {
            Sidebar,
            Thread,
            Composer,
            Inspector,
        }

        let mut regions = Vec::with_capacity(4);
        if !self.state.sidebar_collapsed {
            regions.push(PaneRegion::Sidebar);
        }
        regions.push(PaneRegion::Thread);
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
            PaneRegion::Composer => {
                self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            }
            PaneRegion::Inspector => self.inspector_focus.focus(window, cx),
        }
        cx.notify();
    }

    /// Updates composer send behavior (`EnterSends` vs `ModEnterSends`) live on both textareas.
    pub fn set_send_mode(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        self.state.send_mode = mode;
        let submit_on_enter = mode == SendMode::EnterSends;
        self.composer_input
            .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        self.arena_composer_input
            .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        self.persist_preferences();
        cx.notify();
    }

    /// Toggles local Knowledge Base RAG retrieval on/off for outgoing messages and persists it.
    pub(crate) fn toggle_knowledge_rag(&mut self, cx: &mut Context<Self>) {
        self.state.knowledge_rag_enabled = !self.state.knowledge_rag_enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Applies an [`AssistantPreset`] and synchronizes Inspector sliders & max-tokens input (#29).
    pub fn apply_preset_and_sync(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.apply_preset(preset);
        self.sync_model_param_widgets(window, cx);
        self.persist_preferences();
    }

    /// Synchronizes `temp_slider`, `top_p_slider`, and `max_tokens_input` with `state.model_params`.
    pub(crate) fn sync_model_param_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let temp = self.state.model_params.temperature.unwrap_or(0.7);
        let top_p = self.state.model_params.top_p.unwrap_or(0.95);
        let max_tok = self
            .state
            .model_params
            .max_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "8192".into());

        self.temp_slider
            .update(cx, |slider, cx| slider.set_value(temp, window, cx));
        self.top_p_slider
            .update(cx, |slider, cx| slider.set_value(top_p, window, cx));
        self.max_tokens_input
            .update(cx, |input, cx| input.set_value(max_tok, window, cx));
        let sys_prompt = self
            .state
            .model_params
            .system_prompt
            .clone()
            .or_else(|| self.state.active_preset().map(|p| p.system_prompt.clone()))
            .unwrap_or_default();
        if self.inspector_system_prompt_input.read(cx).value() != sys_prompt {
            self.inspector_system_prompt_input
                .update(cx, |input, cx| input.set_value(sys_prompt, window, cx));
        }
    }

    /// Synchronizes `provider_key_inputs` and `provider_url_inputs` by [`ProviderId`] so multiple
    /// `OpenAiCompatible` provider instances coexist cleanly without clobbering each other.
    pub(crate) fn sync_provider_url_widgets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_ids: HashSet<ProviderId> = self.state.providers.iter().map(|c| c.id).collect();
        self.provider_key_inputs
            .retain(|id, _| active_ids.contains(id));
        self.provider_url_inputs
            .retain(|id, _| active_ids.contains(id));

        for cfg in &self.state.providers {
            self.provider_key_inputs.entry(cfg.id).or_insert_with(|| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Enter API key (stored in OS keychain)")
                        .masked(true)
                })
            });

            if let Some(url_input) = self.provider_url_inputs.get(&cfg.id) {
                let target_url = cfg.base_url.clone();
                if url_input.read(cx).value().as_ref() != target_url.as_str() {
                    url_input.update(cx, |input, cx| {
                        input.set_value(target_url, window, cx);
                    });
                }
            } else {
                let target_url = cfg.base_url.clone();
                let placeholder = cfg.kind.default_base_url();
                let url_input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(placeholder)
                        .default_value(target_url)
                });
                self.provider_url_inputs.insert(cfg.id, url_input);
            }
        }
    }

    /// Installs a curated provider preset by emitting [`AppCommand::InstallProviderPreset`]
    /// and ensuring an independent [`ProviderId`]-keyed provider card exists immediately.
    pub(crate) fn apply_provider_preset(
        &mut self,
        preset: ProviderPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let account = format!("provider:{}", preset.id);
        let already_installed = self
            .state
            .providers
            .iter()
            .any(|c| c.base_url == preset.base_url || c.keychain_account == account);
        if !already_installed {
            self.state.providers.insert(
                0,
                ProviderConfig {
                    id: ProviderId::new(),
                    kind: ProviderKind::OpenAiCompatible,
                    display_name: preset.name.into(),
                    base_url: preset.base_url.into(),
                    enabled: true,
                    keychain_account: account,
                },
            );
            self.sync_provider_url_widgets(window, cx);
        }
        self.emit_command(AppCommand::InstallProviderPreset {
            preset_id: preset.id.into(),
        });
        self.state.push_notification(
            NotificationLevel::Success,
            format!("{} preset installed", preset.name),
            format!("Endpoint ready at {}", preset.base_url),
        );
        cx.notify();
    }

    /// Triggers concurrent loopback probing for Ollama, LM Studio, vLLM, llama.cpp, and peers.
    pub(crate) fn trigger_local_runtime_discovery(&mut self, cx: &mut Context<Self>) {
        self.state.local_discovery_in_progress = true;
        self.emit_command(AppCommand::DiscoverLocalRuntimes);
        cx.notify();
    }
}
