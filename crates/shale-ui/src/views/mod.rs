//! Root GPUI workspace view (`ShaleRootView`) coordinating all modes, panels, overlays, and inputs.

mod arena;
mod composer;
mod empty_state;
mod inspector;
mod overlays;
mod quick_ask;
mod settings;
mod sidebar;
pub mod thread;
mod titlebar;

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, Window, div, prelude::*, px,
};
use shale_core::{
    AppCommand, ArenaTarget, Conversation, ConversationId, ConversationTree, CoreEvent, MessageId,
    ModelParams, NotificationLevel, ProviderKind, ToolApprovalState, ToolCallId,
};

use crate::actions::{
    DismissOverlay, EditAndBranch, FocusSearch, NewChat, OpenCommandPalette, OpenGlobalSearch,
    OpenSettings, SelectPreset1, SelectPreset2, SelectPreset3, SelectPreset4, SelectPreset5,
    SendPrompt, StopGeneration, ToggleArenaMode, ToggleInspector, TogglePerfChip, ToggleQuickAsk,
    ToggleSidebar, ToggleTheme,
};
use crate::state::{AppMode, CommandCallback, ShaleUiState};
use crate::theme::{ShalePalette, apply_shale_dark, apply_shale_light, apply_shale_theme};

/// Root application view mounted inside the main Shale window (or standalone Quick Ask window).
pub struct ShaleRootView {
    pub state: ShaleUiState,
    on_command: CommandCallback,
    focus_handle: FocusHandle,
    pub(crate) scroller: Entity<MessageScrollerState>,
    pub(crate) sidebar_search_input: Entity<InputState>,
    pub(crate) composer_input: Entity<TextareaState>,
    pub(crate) arena_composer_input: Entity<TextareaState>,
    pub(crate) quick_ask_input: Entity<InputState>,
    pub(crate) palette_input: Entity<InputState>,
    pub(crate) global_search_input: Entity<InputState>,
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
        if state.is_dark {
            apply_shale_dark(cx);
        } else {
            apply_shale_light(cx);
        }

        let focus_handle = cx.focus_handle();
        let initial_rows = state.active_message_count();
        let scroller = cx.new(|cx| {
            MessageScrollerState::new(initial_rows, cx).with_uniform_item_height(px(88.))
        });

        let sidebar_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search")
                .clean_on_escape()
        });

        let composer_placeholder = format!(
            "Ask anything — {} for commands",
            crate::theme::platform_shortcut("⌘K", "Ctrl+K")
        );
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(composer_placeholder)
                .auto_grow(1, 8)
                .soft_wrap(true)
                .submit_on_enter(true)
        });

        let arena_composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Send one prompt to all Arena columns...")
                .auto_grow(1, 4)
                .soft_wrap(true)
                .submit_on_enter(true)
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
            InputState::new(window, cx)
                .placeholder("Type a command, model, preset, or theme...")
                .clean_on_escape()
        });

        let search_default = state.search_query.clone();
        let global_search_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Search all messages (SQLite FTS5)...")
                .clean_on_escape();
            if !search_default.is_empty() {
                s = s.default_value(search_default);
            }
            s
        });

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
                    cx.notify();
                }
            },
        ));

        // Main composer enter-to-send
        subscriptions.push(cx.subscribe_in(
            &composer_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event
                    && (*secondary || !*shift)
                {
                    this.submit_composer(window, cx);
                }
            },
        ));

        // Arena composer enter-to-run
        subscriptions.push(cx.subscribe_in(
            &arena_composer_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event
                    && (*secondary || !*shift)
                {
                    this.submit_arena(window, cx);
                }
            },
        ));

        // Quick Ask enter
        subscriptions.push(cx.subscribe_in(
            &quick_ask_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let prompt = state.read(cx).value().to_string();
                    if !prompt.trim().is_empty() {
                        this.state.quick_ask.prompt = prompt.clone();
                        this.emit_command(AppCommand::PromoteQuickAsk {
                            prompt,
                            response: this.state.quick_ask.response.clone(),
                            provider: this.state.quick_ask.provider,
                            model_id: this.state.quick_ask.model_id.clone(),
                        });
                        cx.notify();
                    }
                }
            },
        ));

        // Global search live query emission
        subscriptions.push(cx.subscribe_in(
            &global_search_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    let query = state.read(cx).value().to_string();
                    this.state.search_query = query.clone();
                    this.emit_command(AppCommand::SearchConversations { query, limit: 50 });
                    cx.notify();
                }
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

        focus_handle.focus(window, cx);

        Self {
            state,
            on_command,
            focus_handle,
            scroller,
            sidebar_search_input,
            composer_input,
            arena_composer_input,
            quick_ask_input,
            palette_input,
            global_search_input,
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

    /// Applies an incoming [`CoreEvent`] from the background engine and synchronizes virtualized scroll state.
    pub fn apply_core_event(
        &mut self,
        event: CoreEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effect = self.state.apply_core_event(event);
        if let Some(count) = effect.reset_scroller {
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                if effect.scroll_to_end && count > 0 {
                    s.scroll_to_end(cx);
                }
            });
        } else if let Some(row_ix) = effect.remeasure_row {
            self.scroller.update(cx, |s, cx| {
                s.remeasure_items(row_ix..row_ix + 1, cx);
            });
        }
        if let Some(theme) = effect.imported_theme {
            apply_shale_theme(&theme, cx);
        }
        cx.notify();
    }

    /// Switches the active workspace mode (`Chat`, `Arena`, `QuickAsk`, `Settings`).
    pub fn set_mode(&mut self, mode: AppMode, window: &mut Window, cx: &mut Context<Self>) {
        self.state.mode = mode;
        self.state.command_palette_open = false;
        self.state.global_search_open = false;
        if mode == AppMode::QuickAsk {
            self.quick_ask_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// Toggles between Shale Dark and Shale Light themes atomically.
    pub fn set_theme_dark(&mut self, dark: bool, cx: &mut Context<Self>) {
        self.state.is_dark = dark;
        if dark {
            self.state.active_theme_name = "Shale Dark".into();
            apply_shale_dark(cx);
        } else {
            self.state.active_theme_name = "Shale Light".into();
            apply_shale_light(cx);
        }
        cx.notify();
    }

    /// Opens the Command Palette overlay and focuses its search input.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.global_search_open = false;
        self.state.command_palette_open = true;
        self.state.command_palette_selected = 0;
        self.palette_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Opens the Global FTS5 Search overlay and focuses its search input.
    pub fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.global_search_open = true;
        self.global_search_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Returns a handle to the chat transcript's [`MessageScrollerState`].
    #[must_use]
    pub fn scroller(&self) -> &Entity<MessageScrollerState> {
        &self.scroller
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
        let attachments = std::mem::take(&mut self.state.composer_attachments);
        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));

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
                provider: self.state.active_provider,
                model_id: self.state.active_model_id.clone(),
                params: self.state.model_params.clone(),
            });
            cx.notify();
            return;
        }

        let (conv_id, parent_id) = if let Some(tree) = &self.state.active_tree {
            (tree.conversation().id, tree.conversation().active_leaf)
        } else {
            let conv = Conversation::new(content.chars().take(48).collect::<String>());
            let id = conv.id;
            self.state.active_tree = Some(ConversationTree::new(conv));
            (id, None)
        };

        self.emit_command(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id,
            content,
            attachments,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
            params: self.state.model_params.clone(),
        });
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
                    provider_kind: c.provider_kind,
                    model_id: c.model_id.clone(),
                    params: c.params.clone(),
                })
                .collect()
        } else {
            vec![
                ArenaTarget {
                    provider_kind: ProviderKind::Anthropic,
                    model_id: "claude-sonnet-4-20250514".into(),
                    params: ModelParams::default(),
                },
                ArenaTarget {
                    provider_kind: ProviderKind::OpenAi,
                    model_id: "gpt-4.1".into(),
                    params: ModelParams::default(),
                },
                ArenaTarget {
                    provider_kind: ProviderKind::Google,
                    model_id: "gemini-2.5-pro".into(),
                    params: ModelParams::default(),
                },
                ArenaTarget {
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

    fn select_preset_hotkey(&mut self, slot: u8, cx: &mut Context<Self>) {
        if let Some(preset_id) = self.state.select_preset_slot(slot) {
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
                .on_action(cx.listener(|this, _: &DismissOverlay, _, cx| {
                    this.state.mode = AppMode::Chat;
                    cx.notify();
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
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.state.command_palette_open {
                    this.state.command_palette_open = false;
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
                } else {
                    this.submit_composer(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleArenaMode, window, cx| {
                let next = if this.state.mode == AppMode::Arena {
                    AppMode::Chat
                } else {
                    AppMode::Arena
                };
                this.set_mode(next, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.set_mode(AppMode::Settings, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset1, _, cx| {
                this.select_preset_hotkey(1, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset2, _, cx| {
                this.select_preset_hotkey(2, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset3, _, cx| {
                this.select_preset_hotkey(3, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset4, _, cx| {
                this.select_preset_hotkey(4, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset5, _, cx| {
                this.select_preset_hotkey(5, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.state.sidebar_collapsed = false;
                this.sidebar_search_input
                    .update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &OpenGlobalSearch, window, cx| {
                this.open_global_search(window, cx);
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
            .on_action(cx.listener(|this, _: &ToggleInspector, _, cx| {
                this.state.inspector_collapsed = !this.state.inspector_collapsed;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| {
                let next = !this.state.is_dark;
                this.set_theme_dark(next, cx);
            }))
            .on_action(cx.listener(|this, _: &TogglePerfChip, _, cx| {
                this.state.show_perf_chip = !this.state.show_perf_chip;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, _, cx| {
                this.state.command_palette_open = false;
                this.state.global_search_open = false;
                if this.state.mode == AppMode::QuickAsk {
                    this.state.mode = AppMode::Chat;
                }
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

        if let Some(toast) = self.state.notifications.last().cloned() {
            let accent = match toast.level {
                NotificationLevel::Success => p.success,
                NotificationLevel::Warning => p.warning,
                NotificationLevel::Error => p.danger,
                NotificationLevel::Info => p.primary,
            };
            root = root.child(
                div()
                    .id("shale-toast")
                    .absolute()
                    .right(px(16.))
                    .bottom(px(16.))
                    .max_w(px(340.))
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(accent.opacity(0.5))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(toast.title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child(toast.message),
                            ),
                    ),
            );
        }

        root.into_any_element()
    }
}
