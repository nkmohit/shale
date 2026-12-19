//! Input entity creation and GPUI subscription wiring for [`ShaleRootView`].

use std::cell::RefCell;
use std::collections::HashMap;

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::{AppContext as _, Context, ListAlignment, ListState, ScrollHandle, Window, px};
use shale_core::{AppCommand, MAX_ARENA_COLUMNS, PromptCategory};

use crate::state::{AppMode, CommandCallback, FrameTimingTracker, SendMode, ShaleUiState};
use crate::theme::{
    apply_shale_dark, apply_shale_light, apply_shale_theme_with_typography,
    apply_typography_settings, builtin_all_themes,
};

use super::{McpFormTransport, ShaleRootView, SidebarListSyncKey};

impl ShaleRootView {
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
            apply_shale_theme_with_typography(
                &matched,
                state.ui_font_scale,
                state.prose_size_px,
                state.code_size_px,
                cx,
            );
        } else if state.is_dark {
            apply_shale_dark(cx);
            apply_typography_settings(
                state.prose_size_px,
                state.code_size_px,
                state.ui_font_scale,
                cx,
            );
        } else {
            apply_shale_light(cx);
            apply_typography_settings(
                state.prose_size_px,
                state.code_size_px,
                state.ui_font_scale,
                cx,
            );
        }
        crate::theme::set_always_visible_focus_rings_global(state.always_visible_focus_rings, cx);

        let focus_handle = cx.focus_handle();
        let sidebar_list_focus = cx.focus_handle();
        let thread_focus = cx.focus_handle();
        let inspector_focus = cx.focus_handle();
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
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Ask anything")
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

        let model_picker_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter models or providers..."));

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
            provider_key_inputs.insert(cfg.id, key_input);

            let url_default = cfg.base_url.clone();
            let url_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(cfg.kind.default_base_url())
                    .default_value(url_default)
            });
            provider_url_inputs.insert(cfg.id, url_input);
        }

        let new_folder_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Folder name..."));
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("New title..."));
        let knowledge_folder_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/docs or ./notes"));
        let knowledge_embed_endpoint_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("http://127.0.0.1:11434/v1");
            if !state.knowledge_embeddings.endpoint_url.is_empty() {
                input.set_value(state.knowledge_embeddings.endpoint_url.clone(), window, cx);
            }
            input
        });
        let knowledge_embed_model_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("nomic-embed-text");
            if !state.knowledge_embeddings.model.is_empty() {
                input.set_value(state.knowledge_embeddings.model.clone(), window, cx);
            }
            input
        });
        let import_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(
                "/path/to/export.json (ChatGPT, Claude, Cherry, Open WebUI, MD, JSONL)",
            )
        });
        let external_config_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/claude_desktop_config.json or mcp.json")
        });
        let export_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional custom path (blank = safe Downloads/<title>.md)")
        });
        let budget_str = format!("{:.2}", state.monthly_budget_usd);
        let monthly_budget_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("25.00")
                .default_value(budget_str)
        });
        let initial_sys_prompt = state
            .model_params
            .system_prompt
            .clone()
            .or_else(|| state.active_preset().map(|p| p.system_prompt.clone()))
            .unwrap_or_default();
        let inspector_system_prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("System prompt instructions for this thread...")
                .auto_grow(3, 8)
                .soft_wrap(true);
            if !initial_sys_prompt.is_empty() {
                s = s.default_value(initial_sys_prompt);
            }
            s
        });
        let new_preset_name_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Preset name (e.g. SQL Architect)"));
        let new_preset_desc_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Short description of this persona"));
        let new_preset_icon_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Icon (e.g. bot, terminal)"));
        let new_preset_model_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Default model ID (blank = current)")
        });
        let new_preset_temp_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Temp (0.0–2.0)"));
        let new_preset_top_p_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Top-p (0.0–1.0)"));
        let new_preset_max_tokens_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Max tokens"));
        let new_preset_prompt_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("System prompt instructions...")
                .auto_grow(2, 5)
                .soft_wrap(true)
        });
        let prompt_cmd_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/slug (e.g. /pr-summary)"));
        let prompt_title_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Title (e.g. PR Summary)"));
        let prompt_desc_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Short description"));
        let prompt_body_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Prompt template body. Use {{variable}} or {{variable|default=...}} (built-ins: {{date}}, {{model}}, {{clipboard}}).")
                .auto_grow(3, 7)
                .soft_wrap(true)
        });
        let prompt_json_io_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Paste PromptLibraryExport JSON or click Export JSON...")
                .auto_grow(3, 6)
                .soft_wrap(true)
        });
        let new_mcp_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Server name (e.g. sqlite)"));
        let new_mcp_cmd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Command or URL (e.g. npx -y @modelcontextprotocol/server-memory)")
        });
        let new_mcp_args_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Arguments (optional, e.g. -y @modelcontextprotocol/server-memory)")
        });
        let new_mcp_timeout_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Timeout (s, default 60)"));
        let mcp_secret_rows = vec![Self::make_mcp_secret_row(
            "",
            McpFormTransport::Stdio,
            false,
            window,
            cx,
        )];

        let mut subscriptions = Vec::new();

        // Sidebar filter sync
        subscriptions.push(cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.state.sidebar_search_query = state.read(cx).value().to_string();
                    this.state.bump_sidebar_generation();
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

        // Main composer live token count, slash/mention picker triggers, and SendMode-aware Enter
        subscriptions.push(cx.subscribe_in(
            &composer_input,
            window,
            |this, input_state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let (val, cursor) = {
                        let input = input_state.read(cx);
                        (input.value(), input.cursor())
                    };
                    let matches = this.state.filtered_slash_menu_items(&val);
                    this.state.slash_menu_open = !matches.is_empty();
                    if this.state.slash_menu_selected >= matches.len() {
                        this.state.slash_menu_selected = 0;
                    }
                    if this.state.slash_menu_open {
                        this.state.mention_menu_open = false;
                        this.state.mention_trigger = None;
                        this.state.mention_selected = 0;
                        this.state.knowledge_preview_hits.clear();
                    } else {
                        this.sync_mention_trigger(&val, cursor, cx);
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if *secondary && this.state.has_active_pending_approval() {
                        this.approve_first_pending_tool_call(cx);
                        return;
                    }
                    if this.state.slash_menu_open {
                        this.apply_selected_slash_command(window, cx);
                        return;
                    }
                    if this.state.mention_menu_open {
                        this.apply_selected_mention(window, cx);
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

        // Inline Inspector System Prompt live sync to active model_params.system_prompt
        subscriptions.push(cx.subscribe_in(
            &inspector_system_prompt_input,
            window,
            |this, input_state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let raw = input_state.read(cx).value().to_string();
                    this.state.model_params.system_prompt = if raw.trim().is_empty() {
                        None
                    } else {
                        Some(raw)
                    };
                    cx.notify();
                }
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

        // Quick Ask live prompt sync: Enter streams in place, Cmd/Ctrl-Enter promotes to Chat
        subscriptions.push(cx.subscribe_in(
            &quick_ask_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let live = state.read(cx).value().to_string();
                    this.state.quick_ask.prompt = live;
                    if !this.state.quick_ask.is_streaming
                        && this
                            .state
                            .quick_ask
                            .answered_prompt
                            .as_deref()
                            .map(str::trim)
                            != Some(this.state.quick_ask.prompt.trim())
                    {
                        this.state.quick_ask.clear_answer();
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, .. } => {
                    if *secondary {
                        this.promote_quick_ask(window, cx);
                    } else {
                        this.submit_quick_ask(window, cx);
                    }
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
                    this.state.command_palette_no_match_feedback = false;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.execute_selected_palette_entry(window, cx);
                }
                _ => {}
            },
        ));

        // Model picker live filter + Enter select
        subscriptions.push(cx.subscribe_in(
            &model_picker_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.state.model_picker_query = state.read(cx).value().to_string();
                    this.state.model_picker_selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.apply_selected_model_picker_option(window, cx);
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
                    let query = state.read(cx).value().to_string();
                    this.apply_in_chat_find_query_change(query, cx);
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

        // Max tokens sync & persistence (only persists when value actually changes)
        subscriptions.push(cx.subscribe_in(
            &max_tokens_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    if let Ok(parsed) = state.read(cx).value().trim().parse::<u32>()
                        && this.state.model_params.max_tokens != Some(parsed)
                    {
                        this.state.model_params.max_tokens = Some(parsed);
                        this.persist_preferences();
                    }
                    cx.notify();
                }
            },
        ));

        // Monthly budget sync & persistence
        subscriptions.push(cx.subscribe_in(
            &monthly_budget_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    if let Ok(parsed) = state.read(cx).value().trim().parse::<f64>()
                        && parsed.is_finite()
                        && parsed >= 0.0
                        && (this.state.monthly_budget_usd - parsed).abs() > 1e-6
                    {
                        this.state.monthly_budget_usd = parsed;
                        this.persist_preferences();
                    }
                    cx.notify();
                }
            },
        ));

        // Sidebar new folder Enter-to-create
        subscriptions.push(cx.subscribe_in(
            &new_folder_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_new_folder(window, cx);
                }
            },
        ));

        // Sidebar inline rename Enter-to-save
        subscriptions.push(cx.subscribe_in(
            &rename_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_rename(window, cx);
                }
            },
        ));

        // Knowledge folder Enter-to-add
        subscriptions.push(cx.subscribe_in(
            &knowledge_folder_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_add_knowledge_folder(window, cx);
                }
            },
        ));

        // Temperature slider sync & persist on release
        subscriptions.push(cx.subscribe(
            &temp_slider,
            |this, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) => {
                    this.state.model_params.temperature = Some(val.end());
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.state.model_params.temperature = Some(val.end());
                    this.persist_preferences();
                    cx.notify();
                }
            },
        ));

        // Top-p slider sync & persist on release
        subscriptions.push(
            cx.subscribe(
                &top_p_slider,
                |this, _, event: &SliderEvent, cx| match event {
                    SliderEvent::Change(val) => {
                        this.state.model_params.top_p = Some(val.end());
                        cx.notify();
                    }
                    SliderEvent::Release(val) => {
                        this.state.model_params.top_p = Some(val.end());
                        this.persist_preferences();
                        cx.notify();
                    }
                },
            ),
        );

        // Intercept Up/Down/Tab/Enter/Esc before Textarea keybindings whenever the Slash Command picker is open
        let weak_self = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            let ks = &event.keystroke;
            let no_mods = !ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt;
            if !no_mods {
                return;
            }
            let key = ks.key.as_str();
            if !matches!(key, "down" | "up" | "tab" | "enter" | "escape") {
                return;
            }
            let shift = ks.modifiers.shift;
            let _ = weak_self.update(cx, |this, cx| {
                if this.active_prompt_vars.is_some() {
                    if this.state.mode == AppMode::Chat
                        && !this.has_modal_overlay_open()
                        && this.is_prompt_var_input_focused(window, cx)
                    {
                        match key {
                            "tab" => {
                                this.cycle_prompt_var_focus(shift, window, cx);
                                cx.stop_propagation();
                            }
                            "enter" if !shift => {
                                this.commit_prompt_var_fill(window, cx);
                                cx.stop_propagation();
                            }
                            "escape" => {
                                this.cancel_prompt_var_fill(window, cx);
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }
                    return;
                }
                if !shift && this.state.slash_menu_open {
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
                    return;
                }
                if shift {
                    return;
                }
                if this.state.mention_menu_open {
                    match key {
                        "down" => {
                            this.move_mention_selection(1, cx);
                            cx.stop_propagation();
                        }
                        "up" => {
                            this.move_mention_selection(-1, cx);
                            cx.stop_propagation();
                        }
                        "tab" | "enter" => {
                            this.apply_selected_mention(window, cx);
                            cx.stop_propagation();
                        }
                        "escape" => {
                            this.state.mention_menu_open = false;
                            this.state.mention_trigger = None;
                            this.state.mention_selected = 0;
                            cx.stop_propagation();
                            cx.notify();
                        }
                        _ => {}
                    }
                }
            });
        }));

        // Re-evaluate responsive layout (e.g. inspector auto-collapse) whenever the window resizes.
        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            let vw: f32 = window.viewport_size().width.into();
            this.state.sync_responsive_inspector_for_width(vw);
            cx.notify();
        }));

        focus_handle.focus(window, cx);

        let sidebar_list_state = ListState::new(0, ListAlignment::Top, px(240.));
        let mut view = Self {
            state,
            on_command,
            on_new_window: None,
            focus_handle,
            quick_ask_previous_focus: None,
            sidebar_list_focus,
            thread_focus,
            inspector_focus,
            pane_cycle_index: 0,
            sidebar_list_state,
            sidebar_list_sync_key: SidebarListSyncKey::default(),
            scroller,
            arena_scroll_handles,
            arena_last_offsets,
            arena_sync_in_progress: false,
            arena_entrance_generation: 0,
            sidebar_search_input,
            new_folder_input,
            rename_input,
            composer_input,
            active_prompt_vars: None,
            arena_composer_input,
            quick_ask_input,
            palette_input,
            model_picker_input,
            global_search_input,
            in_chat_find_input,
            zed_theme_input,
            max_tokens_input,
            inspector_system_prompt_input,
            temp_slider,
            top_p_slider,
            provider_key_inputs,
            provider_url_inputs,
            knowledge_folder_input,
            knowledge_embed_endpoint_input,
            knowledge_embed_model_input,
            import_path_input,
            external_config_path_input,
            export_path_input,
            monthly_budget_input,
            editing_preset_id: None,
            new_preset_name_input,
            new_preset_desc_input,
            new_preset_icon_input,
            new_preset_model_input,
            new_preset_temp_input,
            new_preset_top_p_input,
            new_preset_max_tokens_input,
            new_preset_prompt_input,
            preset_editor_hotkey_slot: None,
            preset_editor_provider: None,
            preset_editor_reasoning_effort: None,
            preset_editor_mcp_servers: Vec::new(),
            editing_prompt_id: None,
            prompt_cmd_input,
            prompt_title_input,
            prompt_desc_input,
            prompt_body_input,
            prompt_editor_category: PromptCategory::Custom,
            prompt_editor_is_global: true,
            prompt_json_io_input,
            new_mcp_name_input,
            new_mcp_cmd_input,
            new_mcp_args_input,
            new_mcp_timeout_input,
            mcp_secret_rows,
            mcp_form_transport: McpFormTransport::Stdio,
            editing_mcp_server_id: None,
            approval_preview_cache: RefCell::default(),
            tool_output_preview_cache: RefCell::default(),
            arena_diff_cache: RefCell::default(),
            composer_attachment_preview_cache: RefCell::default(),
            frame_timing: FrameTimingTracker::new(),
            frame_sampler_scheduled: false,
            frame_sampler_generation: 0,
            toast_timer_task: None,
            _subscriptions: subscriptions,
        };
        view.sync_frame_sampler(window, cx);
        view.ensure_toast_timer(cx);
        view
    }
}
