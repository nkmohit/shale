//! Root GPUI workspace view (`ShaleRootView`) coordinating all modes, panels, overlays, and inputs.

mod arena;
mod composer;
mod empty_state;
mod inspector;
pub mod overlays;
mod quick_ask;
mod settings;
mod sidebar;
pub mod thread;
mod titlebar;
mod toast;

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, Focusable, IntoElement, KeyDownEvent,
    ParentElement as _, Render, ScrollHandle, Styled as _, Subscription, Window, div, point,
    prelude::*, px,
};
use shale_core::{
    AppCommand, ArenaTarget, AssistantPreset, ConversationId, CoreEvent, MAX_ARENA_COLUMNS,
    MessageId, ModelParams, NotificationLevel, ProviderKind, ShaleThemeTokens, ThemeAppearance,
    ToolApprovalState, ToolCallId,
};

use crate::actions::{
    DismissOverlay, EditAndBranch, FocusSearch, NewChat, OpenCommandPalette, OpenGlobalSearch,
    OpenSettings, SelectPreset1, SelectPreset2, SelectPreset3, SelectPreset4, SelectPreset5,
    SendPrompt, StopGeneration, ToggleArenaMode, ToggleInspector, ToggleKeyboardCheatSheet,
    TogglePerfChip, ToggleQuickAsk, ToggleSidebar, ToggleTheme, ZoomIn, ZoomOut, ZoomReset,
};
use crate::state::{
    AppMode, CommandCallback, PendingSend, ProviderPreset, SendMode, ShaleUiState,
    filtered_slash_commands,
};
use crate::theme::{
    ShalePalette, apply_shale_dark, apply_shale_light, apply_shale_theme_with_scale,
    apply_ui_font_scale, builtin_all_themes,
};

/// Viewport width threshold below which the Inspector auto-collapses to keep the chat pane roomy.
const INSPECTOR_AUTO_COLLAPSE_WIDTH: f32 = 1180.0;

/// Root application view mounted inside the main Shale window (or standalone Quick Ask window).
pub struct ShaleRootView {
    pub state: ShaleUiState,
    on_command: CommandCallback,
    focus_handle: FocusHandle,
    pub(crate) scroller: Entity<MessageScrollerState>,
    pub(crate) arena_scroll_handles: Vec<ScrollHandle>,
    arena_last_offsets: Vec<f32>,
    arena_sync_in_progress: bool,
    pub(crate) sidebar_search_input: Entity<InputState>,
    pub(crate) composer_input: Entity<TextareaState>,
    pub(crate) arena_composer_input: Entity<TextareaState>,
    pub(crate) quick_ask_input: Entity<InputState>,
    pub(crate) palette_input: Entity<InputState>,
    pub(crate) global_search_input: Entity<InputState>,
    pub(crate) in_chat_find_input: Entity<InputState>,
    pub(crate) zed_theme_input: Entity<TextareaState>,
    pub(crate) max_tokens_input: Entity<InputState>,
    pub(crate) temp_slider: Entity<SliderState>,
    pub(crate) top_p_slider: Entity<SliderState>,
    pub(crate) provider_key_inputs: HashMap<ProviderKind, Entity<InputState>>,
    pub(crate) provider_url_inputs: HashMap<ProviderKind, Entity<InputState>>,
    _subscriptions: Vec<Subscription>,
}

impl ShaleRootView {
    /// Creates a new root view with default empty state and a no-op command sink.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_state(ShaleUiState::default(), Arc::new(|_| {}), window, cx)
    }

    /// Creates a root view wired to initial [`ShaleUiState`] and an [`AppCommand`] callback.
    #[must_use]
    pub fn with_state(
        state: ShaleUiState,
        on_command: CommandCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(matched) = builtin_all_themes()
            .into_iter()
            .find(|t| t.name == state.active_theme_name)
        {
            apply_shale_theme_with_scale(&matched, state.ui_font_scale, cx);
        } else if state.is_dark {
            apply_shale_dark(cx);
            apply_ui_font_scale(state.ui_font_scale, cx);
        } else {
            apply_shale_light(cx);
            apply_ui_font_scale(state.ui_font_scale, cx);
        }

        let focus_handle = cx.focus_handle();
        let initial_rows = state.active_message_count();
        let scroller = cx.new(|cx| {
            MessageScrollerState::new(initial_rows, cx).with_uniform_item_height(px(88.))
        });
        let arena_scroll_handles: Vec<ScrollHandle> = (0..MAX_ARENA_COLUMNS)
            .map(|_| ScrollHandle::new())
            .collect();
        let arena_last_offsets = vec![0.0; MAX_ARENA_COLUMNS];

        let sidebar_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search")
                .clean_on_escape()
        });

        let enter_sends = state.send_mode == SendMode::EnterSends;
        let composer_placeholder = format!(
            "Ask anything — / for slash commands, {} for palette",
            crate::theme::platform_shortcut("⌘K", "Ctrl+K")
        );
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(composer_placeholder)
                .auto_grow(1, 8)
                .soft_wrap(true)
                .submit_on_enter(enter_sends)
        });

        let arena_composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Send one prompt to all Arena columns...")
                .auto_grow(1, 4)
                .soft_wrap(true)
                .submit_on_enter(enter_sends)
        });

        let qa_default = state.quick_ask.prompt.clone();
        let quick_ask_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Ask Shale...");
            if !qa_default.is_empty() {
                s = s.default_value(qa_default);
            }
            s
        });

        let palette_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Type a command, model, preset, or theme...")
        });

        let search_default = state.search_query.clone();
        let global_search_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Search all conversations...");
            if !search_default.is_empty() {
                s = s.default_value(search_default);
            }
            s
        });

        let in_chat_find_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find in conversation..."));

        let zed_theme_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(r##"{"name":"One","themes":[{"name":"One Dark","appearance":"dark","style":{"background":"#282c33"}}]}"##)
                .auto_grow(3, 8)
                .soft_wrap(true)
        });

        let max_tok_str = state
            .model_params
            .max_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "8192".into());
        let max_tokens_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("8192")
                .default_value(max_tok_str)
        });

        let temp_default = state.model_params.temperature.unwrap_or(0.7);
        let temp_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(2.0)
                .step(0.05)
                .default_value(temp_default)
        });

        let top_p_default = state.model_params.top_p.unwrap_or(0.95);
        let top_p_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(top_p_default)
        });

        let mut provider_key_inputs = HashMap::new();
        let mut provider_url_inputs = HashMap::new();
        for cfg in &state.providers {
            let key_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Enter API key (stored in OS keychain)")
                    .masked(true)
            });
            provider_key_inputs.insert(cfg.kind, key_input);

            let url_default = cfg.base_url.clone();
            let url_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(cfg.kind.default_base_url())
                    .default_value(url_default)
            });
            provider_url_inputs.insert(cfg.kind, url_input);
        }

        let mut subscriptions = Vec::new();

        // Sidebar filter sync
        subscriptions.push(cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.state.sidebar_search_query = state.read(cx).value().to_string();
                    let visible = this.state.visible_sidebar_conversation_ids();
                    if let Some(idx) = this.state.sidebar_focused_index {
                        this.state.sidebar_focused_index = if visible.is_empty() {
                            None
                        } else {
                            Some(idx.min(visible.len() - 1))
                        };
                    }
                    cx.notify();
                }
            },
        ));

        // Main composer live token count, slash command picker trigger, and SendMode-aware Enter
        subscriptions.push(cx.subscribe_in(
            &composer_input,
            window,
            |this, input_state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let val = input_state.read(cx).value();
                    let matches = filtered_slash_commands(&val);
                    this.state.slash_menu_open = !matches.is_empty();
                    if this.state.slash_menu_selected >= matches.len() {
                        this.state.slash_menu_selected = 0;
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if this.state.slash_menu_open {
                        this.apply_selected_slash_command(window, cx);
                        return;
                    }
                    let should_send = match this.state.send_mode {
                        SendMode::EnterSends => *secondary || !*shift,
                        SendMode::ModEnterSends => *secondary,
                    };
                    if should_send {
                        this.submit_composer(window, cx);
                    }
                }
                _ => {}
            },
        ));

        // Arena composer SendMode-aware enter-to-run
        subscriptions.push(cx.subscribe_in(
            &arena_composer_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event {
                    let should_send = match this.state.send_mode {
                        SendMode::EnterSends => *secondary || !*shift,
                        SendMode::ModEnterSends => *secondary,
                    };
                    if should_send {
                        this.submit_arena(window, cx);
                    }
                }
            },
        ));

        // Quick Ask live prompt sync + Enter promote & transition to Chat
        subscriptions.push(cx.subscribe_in(
            &quick_ask_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.state.quick_ask.prompt = state.read(cx).value().to_string();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.promote_quick_ask(window, cx);
                }
                _ => {}
            },
        ));

        // Command palette live filter + Enter fallback
        subscriptions.push(cx.subscribe_in(
            &palette_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.state.command_palette_query = state.read(cx).value().to_string();
                    this.state.command_palette_selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.execute_selected_palette_entry(window, cx);
                }
                _ => {}
            },
        ));

        // Global search live query emission + Enter jump
        subscriptions.push(cx.subscribe_in(
            &global_search_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = state.read(cx).value().to_string();
                    this.state.search_query = query.clone();
                    this.state.global_search_selected = 0;
                    this.emit_command(AppCommand::SearchConversations { query, limit: 50 });
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if !this.state.filtered_search_hits().is_empty() {
                        this.open_selected_global_search_hit(window, cx);
                    } else {
                        let query = state.read(cx).value().to_string();
                        this.state.search_query = query.clone();
                        this.emit_command(AppCommand::SearchConversations { query, limit: 50 });
                        cx.notify();
                    }
                }
                _ => {}
            },
        ));

        // In-Chat Find bar live match counting + Enter navigation
        subscriptions.push(cx.subscribe_in(
            &in_chat_find_input,
            window,
            |this, state, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    this.state.in_chat_find_query = state.read(cx).value().to_string();
                    this.state.in_chat_find_current = 0;
                    this.state.recompute_in_chat_find_matches();
                    this.scroll_to_current_in_chat_match(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { shift, .. } => {
                    if *shift {
                        this.in_chat_find_prev(cx);
                    } else {
                        this.in_chat_find_next(cx);
                    }
                }
                _ => {}
            },
        ));

        // Max tokens sync
        subscriptions.push(cx.subscribe_in(
            &max_tokens_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Ok(parsed) = state.read(cx).value().trim().parse::<u32>() {
                        this.state.model_params.max_tokens = Some(parsed);
                    }
                    cx.notify();
                }
            },
        ));

        // Temperature slider sync
        subscriptions.push(cx.subscribe(
            &temp_slider,
            |this, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) | SliderEvent::Release(val) => {
                    this.state.model_params.temperature = Some(val.end());
                    cx.notify();
                }
            },
        ));

        // Top-p slider sync
        subscriptions.push(
            cx.subscribe(
                &top_p_slider,
                |this, _, event: &SliderEvent, cx| match event {
                    SliderEvent::Change(val) | SliderEvent::Release(val) => {
                        this.state.model_params.top_p = Some(val.end());
                        cx.notify();
                    }
                },
            ),
        );

        // Intercept Up/Down/Tab/Enter/Esc before Textarea keybindings whenever the Slash Command picker is open
        let weak_self = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            let ks = &event.keystroke;
            let plain = !ks.modifiers.control
                && !ks.modifiers.platform
                && !ks.modifiers.alt
                && !ks.modifiers.shift;
            if !plain {
                return;
            }
            let key = ks.key.as_str();
            if !matches!(key, "down" | "up" | "tab" | "enter" | "escape") {
                return;
            }
            let _ = weak_self.update(cx, |this, cx| {
                if !this.state.slash_menu_open {
                    return;
                }
                match key {
                    "down" => {
                        this.move_slash_selection(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        this.move_slash_selection(-1, cx);
                        cx.stop_propagation();
                    }
                    "tab" | "enter" => {
                        this.apply_selected_slash_command(window, cx);
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.state.slash_menu_open = false;
                        this.state.slash_menu_selected = 0;
                        cx.stop_propagation();
                        cx.notify();
                    }
                    _ => {}
                }
            });
        }));

        focus_handle.focus(window, cx);

        Self {
            state,
            on_command,
            focus_handle,
            scroller,
            arena_scroll_handles,
            arena_last_offsets,
            arena_sync_in_progress: false,
            sidebar_search_input,
            composer_input,
            arena_composer_input,
            quick_ask_input,
            palette_input,
            global_search_input,
            in_chat_find_input,
            zed_theme_input,
            max_tokens_input,
            temp_slider,
            top_p_slider,
            provider_key_inputs,
            provider_url_inputs,
            _subscriptions: subscriptions,
        }
    }

    /// Creates a standalone borderless Quick Ask window view (for `--quick-ask`).
    #[must_use]
    pub fn quick_ask_window(
        mut state: ShaleUiState,
        on_command: CommandCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        state.mode = AppMode::QuickAsk;
        state.standalone_quick_ask = true;
        let view = Self::with_state(state, on_command, window, cx);
        view.quick_ask_input
            .update(cx, |input, cx| input.focus(window, cx));
        view
    }

    /// Applies an incoming [`CoreEvent`] from the background engine and synchronizes all widgets.
    pub fn apply_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effect = self.state.apply_core_event(event);
        if let Some(count) = effect.reset_scroller {
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                if let Some(row_ix) = effect.scroll_to_row {
                    s.scroll_to_item(row_ix, cx);
                } else if effect.scroll_to_end && count > 0 {
                    s.scroll_to_end(cx);
                }
            });
        } else if let Some(row_ix) = effect.remeasure_row {
            self.scroller.update(cx, |s, cx| {
                s.remeasure_items(row_ix..row_ix + 1, cx);
            });
        }
        if let Some(theme) = effect.imported_theme {
            apply_shale_theme_with_scale(&theme, self.state.ui_font_scale, cx);
        }
        if effect.sync_provider_urls {
            self.sync_provider_url_widgets(window, cx);
        }
        if effect.sync_model_params {
            self.sync_model_param_widgets(window, cx);
        }
        if let Some((conversation_id, message_id, tool_call_id)) = effect.auto_approve_tool_call {
            self.emit_command(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id,
            });
        }
        if let Some(persisted_conv_id) = effect.flush_pending_send
            && let Some(pending) = self.state.pending_send.take()
        {
            let parent_id = self
                .state
                .active_tree
                .as_ref()
                .filter(|t| t.conversation().id == persisted_conv_id)
                .and_then(|t| t.conversation().active_leaf);
            self.emit_command(AppCommand::SendMessage {
                conversation_id: persisted_conv_id,
                parent_id,
                content: pending.content,
                attachments: pending.attachments,
                provider_id: pending.provider_id,
                provider: pending.provider,
                model_id: pending.model_id,
                params: pending.params,
                use_knowledge: pending.use_knowledge,
            });
        }
        cx.notify();
    }

    /// Returns whether the Inspector is effectively collapsed for the current window width.
    #[must_use]
    pub(crate) fn effective_inspector_collapsed(&self, window: &Window) -> bool {
        if self.state.inspector_collapsed {
            return true;
        }
        let vw: f32 = window.viewport_size().width.into();
        vw < INSPECTOR_AUTO_COLLAPSE_WIDTH && !self.state.inspector_user_pinned_open
    }

    /// Estimates the center Chat pane width from the active viewport and open panels.
    #[must_use]
    pub(crate) fn estimated_center_width(&self, window: &Window) -> f32 {
        let vw: f32 = window.viewport_size().width.into();
        let sidebar_w = if self.state.sidebar_collapsed {
            48.0
        } else {
            240.0
        };
        let inspector_w =
            if self.state.mode == AppMode::Chat && !self.effective_inspector_collapsed(window) {
                320.0
            } else {
                0.0
            };
        (vw - sidebar_w - inspector_w).max(320.0)
    }

    /// Toggles the Inspector panel cleanly across both wide and narrow viewports.
    pub fn toggle_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let currently_collapsed = self.effective_inspector_collapsed(window);
        if currently_collapsed {
            self.state.inspector_collapsed = false;
            self.state.inspector_user_pinned_open = true;
        } else {
            self.state.inspector_collapsed = true;
            self.state.inspector_user_pinned_open = false;
        }
        cx.notify();
    }

    /// Switches the active workspace mode (`Chat`, `Arena`, `QuickAsk`, `Settings`).
    pub fn set_mode(&mut self, mode: AppMode, window: &mut Window, cx: &mut Context<Self>) {
        self.state.mode = mode;
        self.state.command_palette_open = false;
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        if mode != AppMode::Chat {
            self.state.in_chat_find_open = false;
        }
        if mode == AppMode::QuickAsk {
            self.quick_ask_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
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

    /// Live-applies any built-in or community/imported [`ShaleThemeTokens`] with active font scale.
    pub fn apply_named_theme(&mut self, tokens: ShaleThemeTokens, cx: &mut Context<Self>) {
        self.state.is_dark = tokens.appearance == ThemeAppearance::Dark;
        self.state.active_theme_name = tokens.name.clone();
        apply_shale_theme_with_scale(&tokens, self.state.ui_font_scale, cx);
        cx.notify();
    }

    /// Cycles through the 6 built-in themes live.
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
        apply_ui_font_scale(self.state.ui_font_scale, cx);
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
    }

    /// Synchronizes `provider_url_inputs` from `state.providers` after SQLite load (#29).
    pub(crate) fn sync_provider_url_widgets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for cfg in &self.state.providers {
            if let Some(url_input) = self.provider_url_inputs.get(&cfg.kind) {
                let target_url = cfg.base_url.clone();
                if url_input.read(cx).value().as_ref() != target_url.as_str() {
                    url_input.update(cx, |input, cx| {
                        input.set_value(target_url, window, cx);
                    });
                }
            }
        }
    }

    /// Applies one of the quick-add OpenAI-compatible provider presets (Groq/DeepSeek/Together/Mistral).
    pub(crate) fn apply_provider_preset(
        &mut self,
        preset: ProviderPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let kind = ProviderKind::OpenAiCompatible;
        if let Some(url_input) = self.provider_url_inputs.get(&kind) {
            url_input.update(cx, |s, cx| {
                s.set_value(preset.base_url, window, cx);
            });
        }
        if let Some(cfg) = self.state.providers.iter_mut().find(|c| c.kind == kind) {
            cfg.base_url = preset.base_url.into();
            let updated = cfg.clone();
            self.emit_command(AppCommand::SaveProviderConfig { config: updated });
        }
        self.state.push_notification(
            NotificationLevel::Success,
            format!("{} preset applied", preset.name),
            format!("Base URL set to {}", preset.base_url),
        );
        cx.notify();
    }

    /// Toggles MCP tools on/off for outgoing turns and persists server enabled states (#29).
    pub(crate) fn toggle_composer_mcp(&mut self, cx: &mut Context<Self>) {
        let next_enabled = !self.state.mcp_enabled_in_composer;
        self.state.mcp_enabled_in_composer = next_enabled;

        if !next_enabled {
            self.state.mcp_previously_enabled_servers.clear();
            let mut to_save = Vec::new();
            for (cfg, _) in &mut self.state.mcp_servers {
                if cfg.enabled {
                    self.state
                        .mcp_previously_enabled_servers
                        .insert(cfg.id.clone());
                    cfg.enabled = false;
                    to_save.push(cfg.clone());
                }
            }
            for config in to_save {
                self.emit_command(AppCommand::SaveMcpServer { config });
            }
        } else {
            let restore_all = self.state.mcp_previously_enabled_servers.is_empty();
            let mut to_save = Vec::new();
            for (cfg, _) in &mut self.state.mcp_servers {
                if restore_all || self.state.mcp_previously_enabled_servers.contains(&cfg.id) {
                    cfg.enabled = true;
                    to_save.push(cfg.clone());
                }
            }
            for config in to_save {
                self.emit_command(AppCommand::SaveMcpServer { config });
            }
        }
        cx.notify();
    }

    /// Toggles the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`).
    pub fn toggle_keyboard_cheatsheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = !self.state.keyboard_cheatsheet_open;
        if !self.state.keyboard_cheatsheet_open {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Moves selection inside the inline Composer `/` slash command menu.
    pub(crate) fn move_slash_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let val = self.composer_input.read(cx).value();
        let len = filtered_slash_commands(&val).len();
        if len == 0 {
            self.state.slash_menu_open = false;
            self.state.slash_menu_selected = 0;
            return;
        }
        let cur = self.state.slash_menu_selected.min(len - 1) as isize;
        self.state.slash_menu_selected = (cur + delta).rem_euclid(len as isize) as usize;
        cx.notify();
    }

    /// Applies the currently highlighted inline `/` slash command from the Composer menu.
    pub(crate) fn apply_selected_slash_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let val = self.composer_input.read(cx).value();
        let cmds = filtered_slash_commands(&val);
        if cmds.is_empty() {
            self.state.slash_menu_open = false;
            return;
        }
        let idx = self.state.slash_menu_selected.min(cmds.len() - 1);
        let cmd = cmds[idx];
        self.state.slash_menu_open = false;
        self.state.slash_menu_selected = 0;

        if cmd.is_action {
            self.composer_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            match cmd.name {
                "/arena" => self.set_mode(AppMode::Arena, window, cx),
                "/theme" => self.cycle_builtin_theme(cx),
                "/clear" => self.create_new_chat(window, cx),
                _ => {}
            }
        } else {
            self.composer_input.update(cx, |s, cx| {
                s.set_value(cmd.template, window, cx);
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// Promotes Quick Ask into Chat mode (and triggers generation when response is empty) (#29).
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
        self.state.quick_ask.prompt = prompt.clone();
        let response = self.state.quick_ask.response.clone();
        let provider = self.state.quick_ask.provider;
        let model_id = self.state.quick_ask.model_id.clone();

        if response.trim().is_empty() {
            // Queue pending send so the engine creates a persisted conversation and immediately streams a reply
            let title: String = prompt.chars().take(48).collect();
            self.state.pending_send = Some(PendingSend {
                content: prompt,
                attachments: Vec::new(),
                provider_id: None,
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
        if self.state.standalone_quick_ask {
            window.remove_window();
            return;
        }
        self.set_mode(AppMode::Chat, window, cx);
        self.focus_handle.focus(window, cx);
    }

    /// Opens the Command Palette overlay and focuses its search input.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.command_palette_open = true;
        self.state.command_palette_selected = 0;
        self.palette_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Opens the Global Search overlay and focuses its search input.
    pub fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.global_search_open = true;
        self.state.global_search_selected = 0;
        self.global_search_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Opens the floating In-Chat Find bar (`Cmd/Ctrl-F`) and focuses its search input.
    pub fn open_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.in_chat_find_open = true;
        self.state.recompute_in_chat_find_matches();
        self.scroll_to_current_in_chat_match(cx);
        self.in_chat_find_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Closes the floating In-Chat Find bar and returns keyboard focus to the root view.
    pub fn close_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.in_chat_find_open = false;
        self.state.highlighted_message_id = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Advances In-Chat Find to the next matching message and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_next(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + 1) % len;
        self.sync_highlighted_in_chat_match();
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Steps In-Chat Find to the previous matching message and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_prev(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + len - 1) % len;
        self.sync_highlighted_in_chat_match();
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    fn sync_highlighted_in_chat_match(&mut self) {
        let target_row = self
            .state
            .in_chat_find_matches
            .get(self.state.in_chat_find_current)
            .copied();
        self.state.highlighted_message_id = target_row
            .and_then(|row_ix| self.state.active_messages().get(row_ix).map(|msg| msg.id));
    }

    fn scroll_to_current_in_chat_match(&mut self, cx: &mut Context<Self>) {
        if let Some(&row_ix) = self
            .state
            .in_chat_find_matches
            .get(self.state.in_chat_find_current)
        {
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row_ix, cx);
            });
        }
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

    fn sync_arena_scroll_from_drift(&mut self) {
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

    fn sync_live_input_values(&mut self, cx: &mut Context<Self>) {
        if self.state.in_chat_find_open {
            let live = self.in_chat_find_input.read(cx).value().to_string();
            if live != self.state.in_chat_find_query {
                self.state.in_chat_find_query = live;
                self.state.in_chat_find_current = 0;
                self.state.recompute_in_chat_find_matches();
                self.scroll_to_current_in_chat_match(cx);
            }
        }
        if self.state.mode == AppMode::QuickAsk {
            let live = self.quick_ask_input.read(cx).value().to_string();
            if live != self.state.quick_ask.prompt {
                self.state.quick_ask.prompt = live;
            }
        }
        // Sync slash menu visibility when composer value changes programmatically (e.g. tests)
        if self.state.mode == AppMode::Chat {
            let draft = self.composer_input.read(cx).value();
            let slash_matches = filtered_slash_commands(&draft);
            if slash_matches.is_empty() && self.state.slash_menu_open {
                self.state.slash_menu_open = false;
                self.state.slash_menu_selected = 0;
            }
        }
    }

    fn move_sidebar_focus(&mut self, delta: isize, cx: &mut Context<Self>) {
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
        cx.notify();
    }

    fn open_focused_sidebar_thread(&mut self, cx: &mut Context<Self>) -> bool {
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
        }
        self.emit_command(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        cx.notify();
        true
    }

    fn handle_capture_key_down(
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

        if self.state.command_palette_open {
            match key {
                "down" => {
                    self.move_palette_selection(1, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    self.move_palette_selection(-1, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    self.execute_selected_palette_entry(window, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    self.state.command_palette_open = false;
                    self.focus_handle.focus(window, cx);
                    cx.stop_propagation();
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

        if self.state.mode == AppMode::QuickAsk && key == "escape" {
            self.dismiss_quick_ask(window, cx);
            cx.stop_propagation();
            return;
        }

        if self.state.in_chat_find_open && key == "escape" {
            self.close_in_chat_find(window, cx);
            cx.stop_propagation();
            return;
        }

        if self.state.mode == AppMode::Chat && !self.state.sidebar_collapsed {
            let root_or_sidebar_focused = self.focus_handle.is_focused(window)
                || self
                    .sidebar_search_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
            if root_or_sidebar_focused {
                match key {
                    "down" => {
                        self.move_sidebar_focus(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        self.move_sidebar_focus(-1, cx);
                        cx.stop_propagation();
                    }
                    "enter"
                        if self.state.sidebar_focused_index.is_some()
                            && self.open_focused_sidebar_thread(cx) =>
                    {
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
        }
    }

    /// Returns a handle to the chat transcript's [`MessageScrollerState`].
    #[must_use]
    pub fn scroller(&self) -> &Entity<MessageScrollerState> {
        &self.scroller
    }

    /// Returns the tracked [`ScrollHandle`] for an Arena comparison column (`0..4`).
    #[must_use]
    pub fn arena_scroll_handle(&self, column_index: usize) -> Option<&ScrollHandle> {
        self.arena_scroll_handles.get(column_index)
    }

    /// Returns the masked API-key [`InputState`] entity for a provider in Settings.
    #[must_use]
    pub fn provider_key_input(&self, kind: ProviderKind) -> Option<&Entity<InputState>> {
        self.provider_key_inputs.get(&kind)
    }

    /// Returns the Base URL [`InputState`] entity for a provider in Settings.
    #[must_use]
    pub fn provider_url_input(&self, kind: ProviderKind) -> Option<&Entity<InputState>> {
        self.provider_url_inputs.get(&kind)
    }

    /// Returns the Inspector temperature [`SliderState`] entity.
    #[must_use]
    pub fn temp_slider(&self) -> &Entity<SliderState> {
        &self.temp_slider
    }

    /// Returns the Inspector top-p [`SliderState`] entity.
    #[must_use]
    pub fn top_p_slider(&self) -> &Entity<SliderState> {
        &self.top_p_slider
    }

    /// Returns the Inspector max-tokens [`InputState`] entity.
    #[must_use]
    pub fn max_tokens_input(&self) -> &Entity<InputState> {
        &self.max_tokens_input
    }

    /// Returns the Arena composer [`TextareaState`] entity.
    #[must_use]
    pub fn arena_composer_input(&self) -> &Entity<TextareaState> {
        &self.arena_composer_input
    }

    /// Returns the Zed theme JSON [`TextareaState`] entity in Settings -> Appearance.
    #[must_use]
    pub fn zed_theme_input(&self) -> &Entity<TextareaState> {
        &self.zed_theme_input
    }

    /// Returns the main chat composer [`TextareaState`] entity.
    #[must_use]
    pub fn composer_input(&self) -> &Entity<TextareaState> {
        &self.composer_input
    }

    /// Returns the Quick Ask [`InputState`] entity.
    #[must_use]
    pub fn quick_ask_input(&self) -> &Entity<InputState> {
        &self.quick_ask_input
    }

    /// Returns the Command Palette [`InputState`] entity.
    #[must_use]
    pub fn palette_input(&self) -> &Entity<InputState> {
        &self.palette_input
    }

    /// Returns the In-Chat Find [`InputState`] entity.
    #[must_use]
    pub fn in_chat_find_input(&self) -> &Entity<InputState> {
        &self.in_chat_find_input
    }

    /// Returns a read-only reference to the current [`ShaleUiState`].
    #[must_use]
    pub fn state(&self) -> &ShaleUiState {
        &self.state
    }

    /// Returns a mutable reference to the current [`ShaleUiState`].
    pub fn state_mut(&mut self) -> &mut ShaleUiState {
        &mut self.state
    }

    pub(crate) fn emit_command(&self, command: AppCommand) {
        (self.on_command)(command);
    }

    pub(crate) fn create_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.mode = AppMode::Chat;
        self.state.active_tree = None;
        self.state.editing_message_id = None;
        self.state.highlighted_message_id = None;
        self.state.pending_send = None;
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
        let content = self.composer_input.read(cx).value().trim().to_owned();
        if content.is_empty() {
            return;
        }
        self.state.slash_menu_open = false;
        let attachments = std::mem::take(&mut self.state.composer_attachments);
        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));

        let use_knowledge = self.state.knowledge_rag_enabled
            && self.state.knowledge_folders.iter().any(|f| f.enabled);

        if let Some(target_id) = self.state.editing_message_id.take()
            && let Some(tree) = &mut self.state.active_tree
        {
            let conv_id = tree.conversation().id;
            let _ = tree.edit_and_branch(target_id, content.clone(), attachments.clone());
            let count = tree.current_active_path().len();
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
            let title = if self.state.auto_title_conversations {
                Some(content.chars().take(48).collect::<String>())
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

    pub(crate) fn submit_arena(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.arena_composer_input.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        self.arena_composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));

        let targets: Vec<ArenaTarget> = if let Some(sess) = &self.state.arena_session {
            sess.columns
                .iter()
                .map(|c| ArenaTarget {
                    provider_id: None,
                    provider_kind: c.provider_kind,
                    model_id: c.model_id.clone(),
                    params: c.params.clone(),
                })
                .collect()
        } else {
            vec![
                ArenaTarget {
                    provider_id: None,
                    provider_kind: ProviderKind::Anthropic,
                    model_id: "claude-sonnet-4-20250514".into(),
                    params: ModelParams::default(),
                },
                ArenaTarget {
                    provider_id: None,
                    provider_kind: ProviderKind::OpenAi,
                    model_id: "gpt-4.1".into(),
                    params: ModelParams::default(),
                },
                ArenaTarget {
                    provider_id: None,
                    provider_kind: ProviderKind::Google,
                    model_id: "gemini-2.5-pro".into(),
                    params: ModelParams::default(),
                },
                ArenaTarget {
                    provider_id: None,
                    provider_kind: ProviderKind::Ollama,
                    model_id: "llama3.3:70b".into(),
                    params: ModelParams::default(),
                },
            ]
        };

        self.emit_command(AppCommand::RunArena { prompt, targets });
        cx.notify();
    }

    pub(crate) fn stop_generation(&mut self, cx: &mut Context<Self>) {
        if let Some(tree) = &self.state.active_tree {
            let conv_id = tree.conversation().id;
            let msg_id = self.state.streaming_message_id();
            self.emit_command(AppCommand::StopGeneration {
                conversation_id: conv_id,
                message_id: msg_id,
            });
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
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && tree.switch_sibling(message_id, delta).is_ok()
        {
            let count = tree.current_active_path().len();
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
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && tree.switch_to_branch(message_id).is_ok()
        {
            let count = tree.current_active_path().len();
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
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
        {
            tc.approval = ToolApprovalState::Approved;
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
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
        {
            tc.approval = ToolApprovalState::Denied {
                reason: reason.clone(),
            };
        }
        self.emit_command(AppCommand::DenyToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            reason,
        });
        cx.notify();
    }

    fn select_preset_hotkey(&mut self, slot: u8, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(preset_id) = self.state.select_preset_slot(slot) {
            self.sync_model_param_widgets(window, cx);
            self.emit_command(AppCommand::SelectPreset { preset_id });
            cx.notify();
        }
    }
}

impl Focusable for ShaleRootView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ShaleRootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_arena_scroll_from_drift();
        self.sync_live_input_values(cx);

        let p = ShalePalette::from_app(cx);
        let sans = cx.theme().font_family.clone();

        if self.state.standalone_quick_ask {
            return div()
                .id("shale-standalone-quick-ask")
                .key_context("Shale")
                .test_support()
                .track_focus(&self.focus_handle)
                .size_full()
                .font_family(sans)
                .flex()
                .items_start()
                .justify_center()
                .p(px(16.))
                .capture_key_down(cx.listener(Self::handle_capture_key_down))
                .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                    this.dismiss_quick_ask(window, cx);
                }))
                .child(self.render_quick_ask_card(window, cx))
                .into_any_element();
        }

        let center = match self.state.mode {
            AppMode::Chat => self.render_thread(window, cx).into_any_element(),
            AppMode::Arena => self.render_arena(window, cx).into_any_element(),
            AppMode::QuickAsk => self.render_thread(window, cx).into_any_element(),
            AppMode::Settings => self.render_settings(window, cx).into_any_element(),
        };

        let show_inspector = self.state.mode == AppMode::Chat;

        let mut root = v_flex()
            .id("shale-root")
            .key_context("Shale")
            .test_support()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(p.background)
            .text_color(p.foreground)
            .font_family(sans)
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.state.command_palette_open {
                    this.state.command_palette_open = false;
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                } else {
                    this.open_command_palette(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickAsk, window, cx| {
                let next = if this.state.mode == AppMode::QuickAsk {
                    AppMode::Chat
                } else {
                    AppMode::QuickAsk
                };
                this.set_mode(next, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| {
                this.create_new_chat(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SendPrompt, window, cx| {
                if this.state.mode == AppMode::Arena {
                    this.submit_arena(window, cx);
                } else if this.state.mode == AppMode::QuickAsk {
                    this.promote_quick_ask(window, cx);
                } else {
                    this.submit_composer(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleArenaMode, window, cx| {
                if this.state.mode == AppMode::QuickAsk {
                    this.open_quick_ask_in_arena(window, cx);
                } else {
                    let next = if this.state.mode == AppMode::Arena {
                        AppMode::Chat
                    } else {
                        AppMode::Arena
                    };
                    this.set_mode(next, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.set_mode(AppMode::Settings, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset1, window, cx| {
                this.select_preset_hotkey(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset2, window, cx| {
                this.select_preset_hotkey(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset3, window, cx| {
                this.select_preset_hotkey(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset4, window, cx| {
                this.select_preset_hotkey(4, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset5, window, cx| {
                this.select_preset_hotkey(5, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if this.state.mode == AppMode::Chat && this.state.active_message_count() > 0 {
                    this.open_in_chat_find(window, cx);
                } else {
                    this.state.sidebar_collapsed = false;
                    this.sidebar_search_input
                        .update(cx, |s, cx| s.focus(window, cx));
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &OpenGlobalSearch, window, cx| {
                this.open_global_search(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &ToggleKeyboardCheatSheet, window, cx| {
                    this.toggle_keyboard_cheatsheet(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                let next = this.state.ui_font_size_px() + 1.0;
                this.set_ui_font_px(next, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                let next = this.state.ui_font_size_px() - 1.0;
                this.set_ui_font_px(next, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.set_ui_font_px(14.0, cx);
            }))
            .on_action(cx.listener(|this, _: &EditAndBranch, window, cx| {
                if let Some(last_user) = this
                    .state
                    .active_messages()
                    .into_iter()
                    .rev()
                    .find(|m| m.role == shale_core::Role::User)
                {
                    let id = last_user.id;
                    let text = last_user.content.clone();
                    this.state.editing_message_id = Some(id);
                    this.composer_input.update(cx, |s, cx| {
                        s.set_value(text, window, cx);
                        s.focus(window, cx);
                    });
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &StopGeneration, _, cx| {
                this.stop_generation(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.state.sidebar_collapsed = !this.state.sidebar_collapsed;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleInspector, window, cx| {
                this.toggle_inspector(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| {
                let next = !this.state.is_dark;
                this.set_theme_dark(next, cx);
            }))
            .on_action(cx.listener(|this, _: &TogglePerfChip, _, cx| {
                this.state.show_perf_chip = !this.state.show_perf_chip;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                this.state.command_palette_open = false;
                this.state.global_search_open = false;
                this.state.keyboard_cheatsheet_open = false;
                this.state.slash_menu_open = false;
                if this.state.in_chat_find_open {
                    this.state.in_chat_find_open = false;
                    this.state.highlighted_message_id = None;
                }
                if this.state.mode == AppMode::QuickAsk {
                    this.dismiss_quick_ask(window, cx);
                    return;
                }
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(self.render_titlebar(window, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.render_sidebar(window, cx))
                    .child(center)
                    .when(show_inspector, |this| {
                        this.child(self.render_inspector(window, cx))
                    }),
            );

        if self.state.mode == AppMode::QuickAsk {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .child(self.render_quick_ask_overlay(window, cx)),
            );
        }

        if self.state.command_palette_open {
            root = root.child(self.render_command_palette(window, cx));
        }

        if self.state.global_search_open {
            root = root.child(self.render_global_search(window, cx));
        }

        if self.state.keyboard_cheatsheet_open {
            root = root.child(self.render_keyboard_cheatsheet(window, cx));
        }

        if !self.state.notifications.is_empty() {
            root = root.child(self.render_toast_stack(window, cx));
        }

        root.into_any_element()
    }
}
