//! Creates the text fields, sliders and scrollers of the root view and subscribes to them.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::VirtualListScrollHandle;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::{
    AppContext as _, Context, Focusable, ListAlignment, ListState, ScrollHandle,
    UniformListScrollHandle, Window, prelude::*, px,
};
use shale_core::{AppCommand, MAX_ARENA_COLUMNS, PromptCategory, ThemeAppearance};

use super::approval_keys::ApprovalKeyGuard;
use crate::i18n::Translate as _;
use crate::state::{AppMode, CommandCallback, FrameTimingTracker, SendMode, ShaleUiState};
use crate::theme::{
    UiFontScale, apply_shale_theme_with_typography, is_shale_theme_applied,
    system_appearance_is_dark,
};

#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
use super::primary_selection;
use super::{
    ArtifactCodeScrollKey, LastActiveWindow, McpFormTransport, ShaleRootView, SidebarListSyncKey,
    TOP_P_SLIDER_WHEN_OFF, composer, composer_drafts, composer_turn, library, overlays,
};

/// Reads a max tokens field: `Some(None)` when blank, `None` unless it is a positive integer.
pub(super) fn parse_max_tokens(text: &str) -> Option<Option<u32>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(None);
    }
    text.parse().ok().filter(|limit| *limit > 0).map(Some)
}

impl ShaleRootView {
    /// Creates a root view wired to initial [`ShaleUiState`] and an [`AppCommand`] callback.
    #[must_use]
    pub fn with_state(
        mut state: ShaleUiState,
        on_command: CommandCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        state.system_is_dark = state
            .reported_system_is_dark
            .unwrap_or_else(|| system_appearance_is_dark(window.appearance()));
        state.sync_theme_with_system();
        // The language is app-wide. A new window takes over the active one before its
        // preferences arrive, and never sets it.
        if let Some(language) = crate::i18n::active_language(cx) {
            state.language = language;
            state.language_at_start = language;
        }

        // Theme, typography and focus rings are app-wide, so a secondary window built from
        // default state must not touch them before its preferences arrive.
        if !state.inherit_global_theme {
            let theme = state.effective_theme();
            if !is_shale_theme_applied(
                &theme.name,
                theme.appearance == ThemeAppearance::Dark,
                state.ui_font_scale,
                state.prose_size_px,
                state.code_size_px,
                cx,
            ) {
                apply_shale_theme_with_typography(
                    &theme,
                    state.ui_font_scale,
                    state.prose_size_px,
                    state.code_size_px,
                    cx,
                );
            }
            crate::theme::set_always_visible_focus_rings_global(
                state.always_visible_focus_rings,
                cx,
            );
        }
        // Before the inputs exist, because they do not hear of a change made in this function.
        crate::theme::sync_caret_blink(window, cx);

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
        let arena_track_scroll_handle = ScrollHandle::new();
        let arena_last_offsets = vec![0.0; MAX_ARENA_COLUMNS];

        let sidebar_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(state.language.t("placeholder-search"))
                .clean_on_escape()
        });

        let enter_sends = state.send_mode == SendMode::EnterSends;
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(state.language.t("placeholder-composer"))
                .auto_grow(1, composer::COMPOSER_FIELD_MAX_ROWS)
                .soft_wrap(true)
                .submit_on_enter(enter_sends)
        });

        let temp_default = state.model_params.temperature.unwrap_or(0.7);
        let temp_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(2.0)
                .step(0.05)
                .default_value(temp_default)
        });

        let top_p_default = state.model_params.top_p.unwrap_or(TOP_P_SLIDER_WHEN_OFF);
        let top_p_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(top_p_default)
        });

        let mut subscriptions = Vec::with_capacity(8);

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.state.window_inactive = !window.is_window_active();
            if !this.state.window_inactive {
                cx.set_global(LastActiveWindow(this.window_handle.window_id()));
            }
            crate::theme::sync_caret_blink(window, cx);
            this.ensure_toast_timer(cx);
        }));

        // A recording ends with its window. `Drop` alone is too late: the event
        // bridge holds this view until its next event or tick.
        let this_window = window.window_handle().window_id();
        let this_view = cx.weak_entity();
        subscriptions.push(cx.on_window_closed(move |cx, closed_window| {
            if closed_window == this_window {
                let _ = this_view.update(cx, |this, _| this.cancel_dictation());
            }
        }));

        // Rating note Enter-to-save
        let rating_note_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("What was good or bad? (optional)"));
        subscriptions.push(cx.subscribe_in(
            &rating_note_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_rating_note(window, cx);
                }
            },
        ));

        // Text in the note field is saved when the focus leaves it, also because its row
        // or the whole window goes away. Quitting is covered by `save_open_rating_notes`.
        let rating_note_focus = cx.focus_handle();
        subscriptions.push(
            cx.on_focus_out(&rating_note_focus, window, |this, _, window, cx| {
                this.save_rating_draft(cx);
                this.close_hidden_rating_note(window, cx);
            }),
        );
        let own_window = window.window_handle().window_id();
        let weak_view = cx.weak_entity();
        subscriptions.push(cx.on_window_closed(move |cx, closed_window| {
            if closed_window == own_window {
                let _ = weak_view.update(cx, |this, cx| this.save_rating_draft(cx));
            }
        }));

        // Sidebar filter sync
        subscriptions.push(cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.state.set_sidebar_search_query(query);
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
                    this.schedule_composer_draft_save(cx);
                    let (val, cursor) = {
                        let input = input_state.read(cx);
                        (input.value(), input.cursor())
                    };
                    this.drop_draft_model_if_composer_empty(cx);
                    // The composer holds text now, or held some until this edit.
                    this.composer_had_draft_since_modifier_change = true;
                    let matches = this.state.filtered_slash_menu_items(&val);
                    // An inserted prompt that is only a command, such as `/clear`, stays text.
                    this.state.slash_menu_open =
                        !matches.is_empty() && this.plain_text_draft.as_deref() != Some(val.trim());
                    // Typing re-sorts the list. A selection kept by position could
                    // point at a server prompt after a command was typed in full.
                    this.state.slash_menu_selected = 0;
                    this.state.slash_menu_navigated = false;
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
                    if this.state.slash_menu_open {
                        let draft = input_state.read(cx).value();
                        if this.state.slash_menu_enter_applies(&draft) {
                            this.apply_selected_slash_command(window, cx);
                            return;
                        }
                        this.state.slash_menu_open = false;
                    }
                    if this.state.mention_menu_open {
                        this.apply_selected_mention(window, cx);
                        return;
                    }
                    // Cmd/Ctrl+Enter also runs the `SendPrompt` action, which has already sent the
                    // composer. Sending here as well would post the draft that comes back when
                    // an edit is submitted.
                    let should_send =
                        this.state.send_mode == SendMode::EnterSends && !*secondary && !*shift;
                    if should_send {
                        this.submit_composer(window, cx);
                    }
                }
                _ => {}
            },
        ));

        // A composition can end without a change event, so watch every update.
        subscriptions.push(
            cx.observe_in(&composer_input, window, |this, _, window, cx| {
                this.apply_held_mcp_replies(window, cx);
            }),
        );

        // Temperature slider sync & persist on release
        subscriptions.push(cx.subscribe(
            &temp_slider,
            |this, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) => {
                    this.state
                        .change_preference(shale_core::PreferenceChange::Temperature(Some(
                            val.end(),
                        )));
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.change_preference(
                        shale_core::PreferenceChange::Temperature(Some(val.end())),
                        cx,
                    );
                }
            },
        ));

        // Top-p slider sync & persist on release
        subscriptions.push(
            cx.subscribe(
                &top_p_slider,
                |this, _, event: &SliderEvent, cx| match event {
                    SliderEvent::Change(val) => {
                        this.state
                            .change_preference(shale_core::PreferenceChange::TopP(Some(val.end())));
                        cx.notify();
                    }
                    SliderEvent::Release(val) => {
                        this.change_preference(
                            shale_core::PreferenceChange::TopP(Some(val.end())),
                            cx,
                        );
                    }
                },
            ),
        );

        // Interceptors see every key press before any handler, including presses that a text input
        // or an overlay consumes. This one comes first, because the next one asks the guard.
        let root_view = cx.weak_entity();
        let root_window = window.window_handle();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() == root_window {
                let _ = root_view.update(cx, |this, cx| {
                    this.track_approval_key_press(&event.keystroke, cx);
                    this.track_answer_key(&event.keystroke, window, cx);
                });
            }
        }));

        // Intercept Up/Down/Tab/Enter/Esc before Textarea keybindings whenever the Slash Command picker is open,
        // and the paging keys, which the model picker's own Input would otherwise consume.
        let weak_self = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            // GPUI also calls the interceptors after the one that stopped the key.
            if ApprovalKeyGuard::current(cx).press_is_swallowed() {
                return;
            }
            let ks = &event.keystroke;
            let no_mods = !ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt;
            if !no_mods {
                return;
            }
            let key = ks.key.as_str();
            if !matches!(
                key,
                "down" | "up" | "tab" | "enter" | "escape" | "home" | "end" | "pageup" | "pagedown"
            ) {
                return;
            }
            let shift = ks.modifiers.shift;
            let _ = weak_self.update(cx, |this, cx| {
                if !shift && this.page_model_picker_selection(key, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.is_prompt_var_input_focused(window, cx) {
                    if this.state.mode == AppMode::Chat && !this.has_modal_overlay_open() {
                        match key {
                            "tab" => {
                                this.cycle_prompt_var_focus(shift, window, cx);
                                cx.stop_propagation();
                            }
                            "down" | "up" if !shift => {
                                let delta = if key == "down" { 1 } else { -1 };
                                if this.move_fill_suggestion(delta, cx) {
                                    cx.stop_propagation();
                                }
                            }
                            "enter" if !shift => {
                                if this.accept_selected_fill_suggestion(window, cx) {
                                    // Holding the key must not go on to submit the form.
                                    ApprovalKeyGuard::update(
                                        cx,
                                        ApprovalKeyGuard::ignore_enter_until_release,
                                    );
                                } else {
                                    this.commit_prompt_var_fill(window, cx);
                                }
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
                        // Enter then reaches the composer, which sends the text as typed.
                        "enter"
                            if !this.state.slash_menu_enter_applies(
                                &this.composer_input.read(cx).value(),
                            ) => {}
                        "tab" | "enter" => {
                            this.apply_selected_slash_command(window, cx);
                            cx.stop_propagation();
                        }
                        "escape" => {
                            this.state.slash_menu_open = false;
                            this.state.slash_menu_selected = 0;
                            this.keep_draft_as_text(cx);
                            cx.stop_propagation();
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
                    return;
                }
                if key == "escape"
                    && this.state.mode == AppMode::Chat
                    && !this.state.pending_over_budget_confirm
                    && !this.state.pending_over_context_confirm
                {
                    let composer = this.composer_input.read(cx);
                    if composer.focus_handle(cx).is_focused(window)
                        && this.template_draft_hint(&composer.value(), cx).is_some()
                    {
                        this.keep_draft_as_text(cx);
                        cx.stop_propagation();
                    }
                }
            });
        }));

        // Re-evaluate responsive layout (e.g. inspector auto-collapse) and live-RSS visibility
        // whenever the window resizes.
        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            let vw: f32 = window.viewport_size().width.into();
            this.state.sync_responsive_inspector_for_width(vw);
            this.sync_live_rss_visibility(window);
            this.sync_frame_sampler(window, cx);
            cx.notify();
        }));

        // Pause both live readouts of the performance chip (RSS and frame rate) when the
        // window loses OS focus or is minimized/hidden, and resume them when it returns.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.sync_live_rss_visibility(window);
            this.sync_frame_sampler(window, cx);
        }));
        // When the focused control leaves the element tree, GPUI dispatches keys to the window root,
        // above this view, so neither shortcuts nor Esc would work. Fall back to a live handle.
        subscriptions.push(cx.on_focus_lost(window, |this, window, cx| {
            let fallback = if !this.state.pending_open_confirm.is_empty() {
                this.open_confirm_cancel_focus.clone()
            } else if this.state.pending_delete.is_some() {
                this.delete_confirm_cancel_focus.clone()
            } else if this.is_dialog_overlay_open() {
                this.dialog_overlay_focus.clone()
            } else if this.state.quick_ask_open {
                this.quick_ask_focus.clone()
            } else {
                this.focus_handle.clone()
            };
            fallback.focus(window, cx);
            // GPUI does not redraw for focus moved by a focus-lost listener.
            window.defer(cx, |window, _| window.refresh());
        }));
        subscriptions.push(cx.observe_window_visibility(
            window,
            |this, _visibility, window, cx| {
                this.sync_live_rss_visibility(window);
                this.sync_frame_sampler(window, cx);
            },
        ));

        // The modifier can be released while another application is active, which no Shale window
        // hears about.
        subscriptions.push(cx.observe_window_activation(window, |_, window, cx| {
            if !window.modifiers().secondary(cx) {
                ApprovalKeyGuard::update(cx, |guard| guard.set_modifier(false));
            }
        }));
        // The hints on the approval card depend on the guard, which any window can change.
        subscriptions.push(cx.observe_global::<ApprovalKeyGuard>(|this, cx| {
            if this.approval_hints_visible || this.state.has_active_pending_approval() {
                cx.notify();
            }
        }));

        // The timer below does not run while the computer sleeps, so waking checks the day again.
        let weak_view = cx.weak_entity();
        subscriptions.push(cx.on_system_wake(move |cx| {
            let _ = weak_view.update(cx, |view, cx| view.refresh_sidebar_day(cx));
        }));
        // No event reports a new time zone or a corrected clock. The user makes such a change in
        // another program, so coming back to this window is the moment to pick it up.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh_sidebar_day(cx);
                if this.state.schema_updated_restart_required.is_none() {
                    this.emit_command(AppCommand::CheckDatabaseSchema);
                }
            }
        }));

        // GPUI also calls this once for every window it opens. On Linux that call only repeats
        // the light default from before the portal's answer, which must not undo
        // `reported_system_is_dark`.
        let mut last_appearance = window.appearance();
        subscriptions.push(
            cx.observe_window_appearance(window, move |this, window, cx| {
                let appearance = window.appearance();
                if appearance != last_appearance {
                    last_appearance = appearance;
                    this.set_system_appearance(appearance, cx);
                }
            }),
        );
        #[cfg(any(target_os = "linux", target_os = "freebsd", test))]
        subscriptions.extend(primary_selection::publish_after_keystrokes(window, cx));

        focus_handle.focus(window, cx);

        let sidebar_list_state = ListState::new(0, ListAlignment::Top, px(240.));
        let artifact_code_focus = cx.focus_handle().tab_stop(true);
        let artifact_code_scroll_handle = UniformListScrollHandle::new();
        // Wrapped rows differ in height, so the scrollbar is right only once all are measured.
        // That happens when a file is opened or the pane width changes, not on every frame.
        let artifact_text_list_state =
            ListState::new(0, ListAlignment::Top, px(240.)).measure_all();
        let mut state = state;
        if state.file_keybindings.is_empty() {
            state.file_keybindings = crate::actions::file_keymap_overrides(cx);
        }
        let mut view = Self {
            state,
            on_command,
            on_new_window: None,
            on_promote_to_chat: None,
            on_in_app_shortcuts_changed: None,
            focus_handle,
            quick_ask_previous_focus: None,
            delete_confirm_focus: cx.focus_handle(),
            delete_confirm_cancel_focus: cx.focus_handle(),
            delete_confirm_previous_focus: None,
            open_confirm_focus: cx.focus_handle(),
            open_confirm_cancel_focus: cx.focus_handle(),
            open_confirm_previous_focus: None,
            standalone_save: None,
            standalone_promote_dispatched: false,
            standalone_save_failed: false,
            promoting_quick_ask: None,
            dialog_overlay_focus: cx.focus_handle(),
            quick_ask_focus: cx.focus_handle(),
            dialog_overlay_origin: None,
            artifact_selector_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            palette_choice: None,
            palette_opened_for_tool_call: None,
            palette_scroll_handle: ScrollHandle::new(),
            palette_scrolled_to: None,
            sidebar_list_focus,
            sidebar_tray_focus: cx.focus_handle(),
            thread_focus,
            inspector_focus,
            pane_cycle_index: 0,
            sidebar_list_state,
            sidebar_list_sync_key: SidebarListSyncKey::default(),
            branch_map_scroll: UniformListScrollHandle::new(),
            branch_map_scroll_anchor: Cell::new(None),
            model_picker_scroll: VirtualListScrollHandle::new(),
            model_picker_mark: overlays::ModelPickerMark::Shown,
            model_picker_row_sizes: None,
            artifact_code_focus,
            artifact_code_scroll_handle,
            artifact_text_list_state,
            artifact_code_scroll_key: ArtifactCodeScrollKey::default(),
            artifact_code_layout_cache: RefCell::default(),
            scroller,
            streaming_text_view: None,
            measured_message_zoom: UiFontScale::from_app(cx),
            arena_scroll_handles,
            settings_scroll_handle: ScrollHandle::new(),
            pending_provider_reveal: None,
            arena_track_scroll_handle,
            arena_last_offsets,
            arena_last_focused: RefCell::default(),
            arena_sync_in_progress: false,
            arena_entrance_generation: 0,
            sidebar_search_input,
            new_folder_input: None,
            tag_input: None,
            rename_input: None,
            rating_note_input,
            rating_note_focus,
            saved_rating_note: None,
            composer_input,
            drafts: composer_drafts::ComposerDrafts::default(),
            composer_had_draft_since_modifier_change: false,
            shortcut_modifier_seen_down: false,
            composer_area_focus: cx.focus_handle(),
            approval_hints_visible: false,
            active_prompt_vars: None,
            plain_text_draft: None,
            held_mcp_replies: Vec::new(),
            arena_composer_input: None,
            arena_restored_prompt: None,
            arena_param_form: None,
            quick_ask_input: None,
            palette_input: None,
            palette_model_rows: Default::default(),
            model_picker_input: None,
            global_search_input: None,
            in_chat_find_input: None,
            zed_theme_input: None,
            max_tokens_input: None,
            inspector_system_prompt_input: None,
            folder_instructions_input: None,
            temp_slider,
            top_p_slider,
            provider_key_inputs: HashMap::new(),
            provider_url_inputs: HashMap::new(),
            provider_price_inputs: HashMap::new(),
            knowledge_folder_input: None,
            knowledge_embed_endpoint_input: None,
            knowledge_embed_model_input: None,
            voice_inputs: None,
            web_search_url_input: None,
            web_search_key_input: None,
            import_path_input: None,
            external_config_path_input: None,
            export_path_input: None,
            monthly_budget_input: None,
            sync_folder_input: None,
            sync_passphrase_input: None,
            picked_export: None,
            last_export_click: None,
            last_save_request: 0,
            export_questions: std::collections::VecDeque::new(),
            library_panel: library::LibraryPanel::default(),
            editing_preset_id: None,
            preset_editor_inputs: None,
            preset_editor_hotkey_slot: None,
            preset_editor_provider: None,
            preset_editor_instance: None,
            preset_editor_reasoning_effort: None,
            preset_editor_tools_enabled: true,
            preset_editor_mcp_servers: Vec::new(),
            preset_editor_fallback: Vec::new(),
            preset_editor_fallback_provider: None,
            editing_prompt_id: None,
            prompt_editor_inputs: None,
            prompt_editor_category: PromptCategory::Custom,
            mcp_editor_inputs: None,
            mcp_secret_rows: Vec::new(),
            mcp_form_transport: McpFormTransport::Stdio,
            editing_mcp_server_id: None,
            elicitation_drafts: HashMap::new(),
            shown_elicitation: None,
            elicitations_shown: 0,
            elicitation_focus: cx.focus_handle(),
            ended_elicitation_focus: cx.focus_handle(),
            ended_elicitation_timer: None,
            approval_preview_cache: RefCell::default(),
            tool_output_preview_cache: RefCell::default(),
            tool_image_cache: RefCell::default(),
            arena_diff_cache: RefCell::default(),
            composer_attachment_preview_cache: RefCell::default(),
            generated_image_cache: RefCell::default(),
            svg_preview_cache: RefCell::default(),
            composer_turn: composer_turn::ComposerTurn::default(),
            attachment_cache: RefCell::default(),
            other_branch_versions: None,
            attachment_preview_opener: None,
            composer_fit: Rc::default(),
            frame_timing: FrameTimingTracker::new(),
            frame_sampler_scheduled: false,
            frame_sampler_idle_frames: 0,
            frame_sampler_redraw: false,
            #[cfg(test)]
            render_count: 0,
            frame_sampler_generation: 0,
            toast_timer_task: None,
            toast_focus_handles: Vec::new(),
            window_handle: window.window_handle(),
            notification_history_scroll: ScrollHandle::new(),
            on_rss_visibility_change: None,
            live_rss_visible: false,
            latency_probe: None,
            plain_copy_task: None,
            arena_copied_column: None,
            arena_copied_reset_task: None,
            zed_theme_import_task: None,
            sidebar_day_timer: None,
            preference_save_task: None,
            max_tokens_before_edit: None,
            _subscriptions: subscriptions,
        };
        view.sync_live_rss_visibility(window);
        // Pre-warm the two lightweight global popover inputs whose `&self`
        // accessors are read directly before opening in existing call sites;
        // all 49 remaining secondary inputs stay deferred until first open.
        view.ensure_palette_input(window, cx);
        view.ensure_model_picker_input(window, cx);
        view.ensure_visible_inputs(window, cx);
        view.join_workspaces(cx);
        view.sync_frame_sampler(window, cx);
        view.ensure_toast_timer(cx);
        view.schedule_sidebar_day_refresh(cx);
        view.init_composer_drafts(window, cx);
        view.sync_streaming_text_view(cx);
        view.focus_composer(window, cx);
        view
    }
}
