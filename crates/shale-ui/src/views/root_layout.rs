//! The shell of the window: panes, modes, new windows, and the `Render` implementation with its
//! actions.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::{
    Context, FocusHandle, Focusable, IntoElement, ParentElement as _, Render, Styled as _, Window,
    canvas, div, prelude::*, px,
};
use shale_core::{AppCommand, ConversationId, NotificationLevel};

use crate::actions::{
    ApprovePendingTool, ArchiveActiveConversation, AttachFile, CompactActiveBranch,
    CopyActiveArtifact, CopyLastCodeBlock, CopyLastResponse, CycleArtifactViewMode, CyclePaneNext,
    CyclePanePrev, DeleteActiveConversation, DenyPendingTool, DismissOverlay, EditAndBranch,
    FocusComposer, FocusSearch, IndentFolder, MoveFolderDown, MoveFolderUp, NewChat, NewWindow,
    NextArtifactVersion, NextDiffHunk, NextSiblingBranch, OpenCommandPalette, OpenGlobalSearch,
    OpenInspectorRequestTab, OpenSettings, OutdentFolder, PasteRaw, PrevArtifactVersion,
    PrevDiffHunk, PrevSiblingBranch, RegenerateConversationTitle, RegenerateLastResponse,
    RenameActiveConversation, RevealArenaModels, SelectAllVisibleChats, SelectPreset1,
    SelectPreset2, SelectPreset3, SelectPreset4, SelectPreset5, SelectPreset6, SelectPreset7,
    SelectPreset8, SelectPreset9, SendPrompt, StopGeneration, TagActiveConversation,
    ToggleArchivedFilter, ToggleArenaBlindMode, ToggleArenaMode, ToggleArtifactPane,
    ToggleContextBudget, ToggleDictation, ToggleInspector, ToggleKeyboardCheatSheet,
    TogglePerfChip, ToggleQuickAsk, ToggleSidebar, ToggleSystemPromptEditor, ToggleTheme, ZoomIn,
    ZoomOut, ZoomReset,
};
use crate::i18n::Translate as _;
use crate::state::{AppMode, SettingsTab};
use crate::theme::ShalePalette;
use crate::views::a11y::AccessRole;

#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
use super::primary_selection;
use super::{NewWindowCallback, PromoteQuickAskCallback, ShaleRootView};

impl ShaleRootView {
    /// Advances the Arena column entrance generation so columns replay their 40 ms stagger.
    pub(crate) fn bump_arena_entrance_generation(&mut self) {
        self.arena_entrance_generation = self.arena_entrance_generation.wrapping_add(1).max(1);
    }

    /// Returns whether the Inspector is effectively collapsed for the current window width.
    #[must_use]
    pub(crate) fn effective_inspector_collapsed(&self, window: &Window) -> bool {
        let vw: f32 = window.viewport_size().width.into();
        self.state.effective_inspector_collapsed_for_width(vw)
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
        let vw: f32 = window.viewport_size().width.into();
        self.state.toggle_inspector_for_width(vw);
        if !self.effective_inspector_collapsed(window) {
            self.ensure_max_tokens_input(window, cx);
            if self.state.inspector_system_prompt_open {
                self.ensure_inspector_system_prompt_input(window, cx);
            }
            self.maybe_load_inspected_request(window, cx);
        }
        self.persist_preferences();
        cx.notify();
    }

    /// Switches the active workspace mode (`Chat`, `Arena`, `Settings`).
    pub fn set_mode(&mut self, mode: AppMode, window: &mut Window, cx: &mut Context<Self>) {
        let was_mode = self.state.mode;
        let was_arena = was_mode == AppMode::Arena;
        // Settings always opens at the top; a provider deep link scrolls on from there.
        if mode == AppMode::Settings && was_mode != AppMode::Settings {
            self.settings_scroll_handle.set_offset(Default::default());
        }
        self.pending_provider_reveal = None;
        self.close_quick_ask_state(cx);
        self.state.mode = mode;
        if was_mode != mode {
            self.state.clear_transient_keybinding_state();
        } else {
            self.state.recording_global_shortcut = false;
            self.state.recording_in_app_action = None;
            self.state.in_app_shortcut_conflict = None;
        }
        if self.state.pending_delete.is_some() {
            self.cancel_pending_delete(window, cx);
        }
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.dialog_overlay_origin = None;
        if mode != AppMode::Chat && self.state.in_chat_find_open {
            self.close_in_chat_find_state(cx);
        }
        if mode == AppMode::Arena {
            self.state.sync_default_arena_slots();
            self.ensure_arena_composer_input(window, cx);
            if !was_arena {
                self.bump_arena_entrance_generation();
            }
        } else if mode == AppMode::Settings {
            self.ensure_settings_tab_inputs(self.state.settings_tab, window, cx);
            if was_mode != AppMode::Settings && self.state.settings_tab == SettingsTab::Keybindings
            {
                self.state.announce_visible_global_shortcut_conflict();
            }
        }
        cx.notify();
    }

    /// Opens Settings directly to `tab`, clearing transient keybinding state when leaving
    /// Keyboard shortcuts and announcing visible shortcut conflicts once on entry.
    pub(crate) fn open_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_settings = self.state.mode == AppMode::Settings;
        let tab_changed = self.state.settings_tab != tab;
        if tab_changed {
            self.state.clear_transient_keybinding_state();
        }
        self.state.settings_tab = tab;
        self.set_mode(AppMode::Settings, window, cx);
        if was_settings && tab_changed && tab == SettingsTab::Keybindings {
            self.state.announce_visible_global_shortcut_conflict();
        }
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

    /// Attaches a host callback invoked after a standalone Quick Ask window saves
    /// a promoted conversation, allowing the host to open or activate a workspace
    /// window before closing the panel.
    #[must_use]
    pub fn with_promote_to_chat_callback(mut self, callback: PromoteQuickAskCallback) -> Self {
        self.on_promote_to_chat = Some(callback);
        self
    }

    /// Attaches a callback notified whenever active in-app keybindings change.
    #[must_use]
    pub fn with_in_app_shortcuts_callback(
        mut self,
        callback: super::InAppShortcutsCallback,
    ) -> Self {
        self.on_in_app_shortcuts_changed = Some(callback);
        self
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
    fn render_schema_updated_banner(&self, p: &ShalePalette) -> impl IntoElement {
        div()
            .id("schema-updated-banner")
            .role(AccessRole::Alert)
            .test_support()
            .flex_shrink_0()
            .w_full()
            .px(px(14.))
            .py(px(8.))
            .bg(p.danger.opacity(0.12))
            .border_b_1()
            .border_color(p.danger.opacity(0.4))
            .text_sm()
            .text_color(p.danger_on_tint)
            .child(self.state.language.t("schema-updated-restart-banner"))
    }
}

impl Focusable for ShaleRootView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Mouse handling for the PRIMARY selection, on systems that have one.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn primary_selection_listeners(cx: &Context<ShaleRootView>) -> Option<gpui_kit::AnyElement> {
    Some(primary_selection::mouse_listeners(cx).into_any_element())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", test)))]
fn primary_selection_listeners(_: &Context<ShaleRootView>) -> Option<gpui_kit::AnyElement> {
    None
}

impl Render for ShaleRootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(probe) = &self.latency_probe {
            probe.begin_render(window, cx, self.state.active_message_count());
        }
        self.ensure_visible_inputs(window, cx);
        #[cfg(test)]
        {
            self.render_count += 1;
        }
        self.note_render_for_frame_sampler(window, cx);
        self.sync_arena_scroll_from_drift();
        self.sync_live_input_values(cx);
        self.attachment_cache.get_mut().begin_render();
        // The model, chat, branch and budget can change in many places (pickers, presets,
        // shortcuts, settings, engine events), so over-budget questions are checked here,
        // before their banner is drawn.
        self.state.drop_stale_over_budget_confirms();
        self.tool_image_cache.get_mut().begin_render();
        self.settle_watched_activity(cx);
        self.expire_picked_export_path(window, cx);

        let p = ShalePalette::from_app(cx);
        let sans = cx.theme().font_family.clone();

        if self.state.standalone_quick_ask {
            return div()
                .id("shale-standalone-quick-ask")
                .role(AccessRole::Application)
                .aria_label("Shale Quick Ask")
                .key_context("Shale")
                .test_support()
                .track_focus(&self.focus_handle)
                .size_full()
                .overflow_hidden()
                .font_family(sans)
                .flex()
                .items_start()
                .justify_center()
                .p(px(16.))
                .capture_key_down(cx.listener(Self::handle_capture_key_down))
                // The approval keys are tracked in every window. See `ApprovalKeyGuard`.
                .capture_key_up(cx.listener(Self::handle_capture_key_up))
                .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
                .on_action(cx.listener(|this, _: &SendPrompt, window, cx| {
                    this.promote_quick_ask(window, cx);
                }))
                .on_action(cx.listener(|this, _: &StopGeneration, _, cx| {
                    this.cancel_quick_ask(cx);
                }))
                .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                    if !this.dismiss_quick_ask_transient(window, cx) {
                        this.dismiss_quick_ask(window, cx);
                    }
                }))
                .child(match self.state.schema_updated_restart_required {
                    Some(_) => v_flex()
                        .w_full()
                        .h_full()
                        .min_h_0()
                        .items_center()
                        .gap(px(8.))
                        .child(self.render_schema_updated_banner(&p))
                        .child(
                            div()
                                .w_full()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .items_start()
                                .justify_center()
                                .child(self.render_quick_ask_card(window, cx)),
                        )
                        .into_any_element(),
                    None => self.render_quick_ask_card(window, cx).into_any_element(),
                })
                .children(primary_selection_listeners(cx))
                .children(self.render_live_regions(window, cx))
                .into_any_element();
        }

        self.sync_shown_elicitation(window, cx);
        // Checked here because many paths lead to the page, and an answer can get lost.
        if let Some(period) = self.state.take_missing_usage_period() {
            self.emit_command(AppCommand::RequestCostSummary { period });
        }

        // Remember drafts that never pass through a text change event, such as attachments and URL
        // fetches. A fetch can fail and leave the composer empty while the modifier key is down.
        self.composer_had_draft_since_modifier_change |= self.composer_holds_draft(cx);
        if self.approval_hints_visible || self.state.has_active_pending_approval() {
            self.schedule_approval_hint_sync(window, cx);
        }

        let center = match self.state.mode {
            AppMode::Chat => {
                self.sync_message_list_zoom(cx);
                self.render_thread(window, cx).into_any_element()
            }
            AppMode::Arena => self.render_arena(window, cx).into_any_element(),
            AppMode::Settings => self.render_settings(window, cx).into_any_element(),
        };
        // Chat places the card above its composer. Elsewhere it goes below the
        // page, because a tool call can wait while the user looks at something else.
        let center = match self.state.mode {
            AppMode::Chat => center,
            AppMode::Arena | AppMode::Settings => match self.render_elicitation_card(cx) {
                Some(card) => v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .child(center)
                    .child(card)
                    .into_any_element(),
                None => center,
            },
        };

        let viewport_w: f32 = window.viewport_size().width.into();
        let show_artifact_pane = self.state.mode == AppMode::Chat && self.state.artifact_pane.open;
        let show_inspector = self.state.mode == AppMode::Chat
            && !(show_artifact_pane
                && viewport_w < crate::state::ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH);

        let recording_shortcut = (self.state.recording_global_shortcut
            || self.state.recording_in_app_action.is_some())
            && self.state.mode == AppMode::Settings
            && self.state.settings_tab == SettingsTab::Keybindings;
        let key_ctx = if recording_shortcut {
            "ShaleRecordingShortcut"
        } else if self.state.pending_delete.is_some()
            || !self.state.pending_open_confirm.is_empty()
            || self.state.folder_ui.editor.is_some()
        {
            // No workspace shortcut may act behind the dialog; Escape is handled in
            // `handle_capture_key_down`.
            "ShaleConfirmingDelete"
        } else if self.state.has_active_pending_approval()
            // Keys pressed on a server's question never answer a tool call.
            && !self.elicitation_focus.contains_focused(window, cx)
        {
            "Shale PendingApproval"
        } else {
            "Shale"
        };

        let mut root = v_flex()
            .id("shale-root")
            .role(AccessRole::Application)
            .aria_label("Shale")
            .key_context(key_ctx)
            .test_support()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(p.background)
            .text_color(p.foreground)
            .font_family(sans)
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .capture_key_up(cx.listener(Self::handle_capture_key_up))
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            // Always present, because only a change of its text is announced.
            .child(
                LiveRegion::new("elicitation-announcement", self.elicitation_announcement())
                    .absolute()
                    .size_0()
                    .overflow_hidden(),
            )
            // Always present, so that it is drawn when it gets the focus.
            .child(self.render_ended_elicitation_focus(cx))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.state.command_palette_open {
                    this.close_command_palette(window, cx);
                    this.restore_dialog_overlay_origin(window, cx);
                    cx.notify();
                } else {
                    this.open_command_palette(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickAsk, window, cx| {
                this.toggle_quick_ask(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| {
                this.create_new_chat(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ApprovePendingTool, window, cx| {
                if this.approval_key_answers(window, cx) {
                    this.approve_first_pending_tool_call(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DenyPendingTool, window, cx| {
                if this.approval_key_answers(window, cx) {
                    this.deny_first_pending_tool_call(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SendPrompt, window, cx| {
                if this.state.quick_ask_open {
                    this.promote_quick_ask(window, cx);
                } else if this.state.mode == AppMode::Arena {
                    this.submit_arena(window, cx);
                } else if this.state.first_pending_tool_call().is_none()
                    || this.is_composer_area_focused(window)
                {
                    this.submit_composer(window, cx);
                }
                // While a tool call waits, a send ends its turn and denies it, so only the
                // composer itself may send the draft.
            }))
            .on_action(cx.listener(|this, _: &ToggleArenaMode, window, cx| {
                if this.state.quick_ask_open {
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
            .on_action(cx.listener(|this, _: &SelectPreset6, window, cx| {
                this.select_preset_hotkey(6, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset7, window, cx| {
                this.select_preset_hotkey(7, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset8, window, cx| {
                this.select_preset_hotkey(8, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset9, window, cx| {
                this.select_preset_hotkey(9, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                let sidebar_focused = this.sidebar_list_focus.contains_focused(window, cx)
                    || this
                        .sidebar_search_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window);
                if this.state.mode == AppMode::Chat
                    && this.state.active_message_count() > 0
                    && !sidebar_focused
                {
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
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| {
                this.focus_composer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.step_ui_font_scale(0.05, cx);
                let pct = (this.state.ui_font_scale * 100.0).round() as u32;
                this.state.push_notification(
                    NotificationLevel::Info,
                    "Zoom",
                    format!("Zoom {pct}%"),
                );
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.step_ui_font_scale(-0.05, cx);
                let pct = (this.state.ui_font_scale * 100.0).round() as u32;
                this.state.push_notification(
                    NotificationLevel::Info,
                    "Zoom",
                    format!("Zoom {pct}%"),
                );
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.set_ui_font_scale(1.0, cx);
                this.state
                    .push_notification(NotificationLevel::Info, "Zoom", "Zoom 100%");
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewWindow, _, cx| {
                this.open_new_window(None, cx);
            }))
            .on_action(cx.listener(|this, _: &CyclePaneNext, window, cx| {
                this.cycle_pane_focus(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CyclePanePrev, window, cx| {
                this.cycle_pane_focus(false, window, cx);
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
                    this.start_edit_and_branch(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RegenerateLastResponse, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.regenerate_last_response(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyLastResponse, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.copy_last_response(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyLastCodeBlock, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.copy_last_code_block(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PrevSiblingBranch, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.switch_last_sibling_branch(-1, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextSiblingBranch, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.switch_last_sibling_branch(1, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &RenameActiveConversation, window, cx| {
                    if !this.is_typing_in_input(window, cx) {
                        this.rename_focused_sidebar_or_active_conversation(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &DeleteActiveConversation, window, cx| {
                    if !this.is_typing_in_input(window, cx) {
                        this.request_delete_active_conversation(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &ArchiveActiveConversation, window, cx| {
                    if !this.is_typing_in_input(window, cx) {
                        this.toggle_archive_active_conversation(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleArchivedFilter, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.toggle_archived_filter(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &TagActiveConversation, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.begin_tag_active_conversation(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAllVisibleChats, window, cx| {
                if !this.is_typing_in_input(window, cx) {
                    this.select_all_visible_chats(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &MoveFolderUp, window, cx| {
                let _ =
                    this.try_move_focused_folder(crate::state::FolderKeyboardMove::Up, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveFolderDown, window, cx| {
                let _ = this.try_move_focused_folder(
                    crate::state::FolderKeyboardMove::Down,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &IndentFolder, window, cx| {
                let _ = this.try_move_focused_folder(
                    crate::state::FolderKeyboardMove::Indent,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &OutdentFolder, window, cx| {
                let _ = this.try_move_focused_folder(
                    crate::state::FolderKeyboardMove::Outdent,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &ToggleArenaBlindMode, _, cx| {
                if this.arena_shortcuts_enabled() {
                    this.state.toggle_arena_blind_mode();
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &RevealArenaModels, _, cx| {
                if this.arena_shortcuts_enabled() && this.state.is_arena_blind_hidden() {
                    this.state.reveal_arena_blind_models();
                    cx.notify();
                }
            }))
            .on_action(
                cx.listener(|this, _: &OpenInspectorRequestTab, window, cx| {
                    this.open_inspector_request_tab(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &StopGeneration, _, cx| {
                this.stop_generation(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleArtifactPane, window, cx| {
                this.toggle_artifact_pane(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CycleArtifactViewMode, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.cycle_artifact_view_mode();
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &PrevArtifactVersion, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_artifact_version(-1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &NextArtifactVersion, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_artifact_version(1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &PrevDiffHunk, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_diff_hunk(-1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &NextDiffHunk, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_diff_hunk(1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &CopyActiveArtifact, _, cx| {
                if this.state.artifact_pane.open {
                    this.copy_active_artifact(cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSystemPromptEditor, window, cx| {
                    this.toggle_system_prompt_editor(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| {
                let next = !this.state.is_dark;
                this.set_theme_dark(next, cx);
            }))
            .on_action(cx.listener(|this, _: &TogglePerfChip, window, cx| {
                this.set_show_perf_chip(!this.state.show_perf_chip, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AttachFile, window, cx| {
                this.prompt_attach_files(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDictation, window, cx| {
                this.toggle_dictation(window, cx);
            }))
            .on_action(cx.listener(|this, _: &PasteRaw, window, cx| {
                this.paste_raw_into_composer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleContextBudget, _, cx| {
                this.toggle_context_budget_popover(cx);
            }))
            .on_action(cx.listener(|this, _: &CompactActiveBranch, window, cx| {
                this.compact_active_branch(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &RegenerateConversationTitle, window, cx| {
                    this.regenerate_active_title(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                if this.is_rating_note_focused(window, cx) {
                    this.close_rating_note(window, cx);
                    return;
                }
                if this.is_folder_editor_on_top() {
                    this.dismiss_folder_editor(window, cx);
                    return;
                }
                if this.state.quick_ask_open
                    && !this.state.command_palette_open
                    && this.state.model_picker_target.is_none()
                    && !this.state.global_search_open
                    && !this.state.keyboard_cheatsheet_open
                    && !this.state.notification_history_open
                {
                    if !this.dismiss_quick_ask_transient(window, cx) {
                        this.dismiss_quick_ask(window, cx);
                    }
                    return;
                }
                let had_dialog_overlay = this.is_dialog_overlay_open();
                let dismissed_other = this.state.command_palette_open
                    || this.state.model_picker_target.is_some()
                    || this.state.quick_ask_open
                    || this.state.global_search_open
                    || this.state.keyboard_cheatsheet_open
                    || this.state.notification_history_open
                    || this.state.slash_menu_open
                    || this.state.mention_menu_open
                    || this.state.preview_attachment_id.is_some()
                    || this.state.context_budget_popover_open
                    || this.state.pending_over_budget_confirm
                    || this.state.pending_over_context_confirm
                    || this.state.pending_text_only_images_confirm
                    || this.state.pending_arena_over_budget_confirm
                    || this.state.pending_arena_leave.is_some()
                    || this.state.active_pending_paid_command().is_some()
                    || this.state.pending_delete_message_id.is_some()
                    || this.state.creating_folder
                    || this.state.renaming_folder_id.is_some()
                    || this.state.renaming_conversation_id.is_some()
                    || this.state.active_thread_menu_id.is_some()
                    || this.state.tagging_conversation_id.is_some()
                    || this.state.bulk_move_picker_open
                    || this.state.in_chat_find_open;
                // Only when `Esc` had nothing else to close, so that it cannot also discard fields.
                let cancels_prompt_fields = !dismissed_other
                    && this.state.mode == AppMode::Chat
                    && this.active_prompt_vars.is_some();
                let dismissed_transient = dismissed_other || cancels_prompt_fields;
                // Escape declines only the folder prompt on screen: not the folders waiting
                // behind it, and none at all while it closes something else or while
                // another mode hides the composer.
                let declines_folder_prompt = !dismissed_transient
                    && this.state.mode == AppMode::Chat
                    && !this.state.pending_folder_proposals.is_empty();
                let dismissed_transient = dismissed_transient || declines_folder_prompt;
                this.close_command_palette(window, cx);
                this.close_model_picker(window, cx);
                this.state.global_search_open = false;
                this.state.keyboard_cheatsheet_open = false;
                this.state.notification_history_open = false;
                this.state.slash_menu_open = false;
                this.state.mention_menu_open = false;
                this.state.mention_trigger = None;
                this.state.mention_selected = 0;
                let preview_opener = this.close_attachment_preview();
                this.state.context_budget_popover_open = false;
                this.state.clear_over_budget_confirms();
                this.state.clear_over_context_confirm();
                this.state.pending_text_only_images_confirm = false;
                if declines_folder_prompt {
                    this.state.pending_folder_proposals.remove(0);
                }
                this.state.pending_delete_message_id = None;
                if cancels_prompt_fields {
                    this.cancel_prompt_var_fill(window, cx);
                }
                let was_creating_folder = this.state.creating_folder;
                this.state.creating_folder = false;
                if was_creating_folder {
                    this.state.bump_sidebar_generation();
                }
                this.state.renaming_folder_id = None;
                this.state.renaming_conversation_id = None;
                this.state.active_thread_menu_id = None;
                this.state.tagging_conversation_id = None;
                this.state.bulk_move_picker_open = false;
                if this.state.in_chat_find_open {
                    this.close_in_chat_find_state(cx);
                }
                if !dismissed_transient && this.cancel_dictation() {
                    // Keep typing focus: only the recording was dismissed.
                    cx.notify();
                    return;
                }
                let mut closed_artifact_list = false;
                if !dismissed_transient
                    && this.state.mode == AppMode::Chat
                    && !this.state.selected_conversation_ids.is_empty()
                {
                    this.state.clear_conversation_selection();
                } else if !dismissed_transient && this.state.editing_message_id.is_some() {
                    this.cancel_edit_and_branch(window, cx);
                } else if !dismissed_transient
                    && this.state.mode == AppMode::Chat
                    && this.state.artifact_pane.open
                {
                    if this.state.artifact_pane.dropdown_open {
                        this.state.artifact_pane.dropdown_open = false;
                        closed_artifact_list = true;
                    } else {
                        this.close_artifact_pane(cx);
                    }
                } else if !dismissed_transient && this.state.mode == AppMode::Arena {
                    if this.state.arena_param_editor.is_some() {
                        this.state.arena_param_editor = None;
                    } else {
                        this.state.arena_history.open = false;
                        this.state.arena_leaderboard.open = false;
                    }
                }
                if had_dialog_overlay {
                    this.restore_dialog_overlay_origin(window, cx);
                } else if closed_artifact_list {
                    this.artifact_selector_focus.focus(window, cx);
                } else {
                    preview_opener
                        .as_ref()
                        .unwrap_or(&this.focus_handle)
                        .focus(window, cx);
                }
                cx.notify();
            }))
            // The menu bar dispatches these without going through the key context, so they are left
            // out while the delete dialog is open. macOS then disables their menu items.
            .when(
                self.state.pending_delete.is_none() && self.state.pending_open_confirm.is_empty(),
                |root| {
                    root.on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                        this.set_mode(AppMode::Settings, window, cx);
                    }))
                    .on_action(
                        cx.listener(|this, _: &ToggleKeyboardCheatSheet, window, cx| {
                            this.toggle_keyboard_cheatsheet(window, cx);
                        }),
                    )
                    .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                        this.state.sidebar_collapsed = !this.state.sidebar_collapsed;
                        this.persist_preferences();
                        cx.notify();
                    }))
                    .on_action(cx.listener(
                        |this, _: &ToggleInspector, window, cx| {
                            this.toggle_inspector(window, cx);
                        },
                    ))
                },
            )
            .on_mouse_move(
                cx.listener(|this, event: &gpui_kit::MouseMoveEvent, _, cx| {
                    if let Some((start_x, start_w)) = this.state.artifact_pane.resizing_anchor {
                        if event.pressed_button != Some(gpui_kit::MouseButton::Left) {
                            this.finish_artifact_pane_resize(cx);
                            return;
                        }
                        let cur_x: f32 = event.position.x.into();
                        let delta = start_x - cur_x;
                        this.state.artifact_pane.set_width(start_w + delta);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                    this.finish_artifact_pane_resize(cx);
                }),
            )
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                    this.finish_artifact_pane_resize(cx);
                }),
            )
            .child(self.render_titlebar(window, cx))
            .when_some(self.state.schema_updated_restart_required, |this, _| {
                this.child(self.render_schema_updated_banner(&p))
            })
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
                    .when(show_artifact_pane, |this| {
                        this.child(self.render_artifact_pane(window, cx))
                    })
                    .when(show_inspector, |this| {
                        this.child(self.render_inspector(window, cx))
                    }),
            );

        root = root.children(primary_selection_listeners(cx));

        if let Some(editor) = self.state.folder_ui.editor.clone() {
            root = root.child(self.render_folder_editor(editor, cx));
        }

        if self.state.quick_ask_open {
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

        if self.state.model_picker_target.is_some() {
            root = root.child(self.render_model_picker(window, cx));
        }

        if self.state.global_search_open {
            root = root.child(self.render_global_search(window, cx));
        }

        if self.state.keyboard_cheatsheet_open {
            root = root.child(self.render_keyboard_cheatsheet(window, cx));
        }

        if let Some(pending) = &self.state.pending_delete {
            root = root.child(self.render_delete_confirm(pending, cx));
        }

        if let Some(pending) = self.state.pending_open_confirm.front() {
            root = root.child(self.render_open_confirm(pending, cx));
        }

        if self.state.notification_history_open {
            root = root.child(self.render_notification_history(cx));
        }

        self.sync_toast_focus_handles(window, cx);
        if !self.state.notifications.is_empty() {
            self.ensure_toast_timer(cx);
            root = root.child(self.render_toast_stack(window, cx));
        }
        root = root.children(self.render_live_regions(window, cx));

        if let Some(probe) = &self.latency_probe {
            let probe = probe.clone_handle();
            let weak_view = cx.entity().downgrade();
            let composer_input = self.composer_input.clone();
            let scroller = self.scroller.clone();
            root = root.child(
                div().absolute().w(px(0.)).h(px(0.)).child(
                    canvas(
                        |_, _, _| {},
                        move |_, _, window, cx| {
                            let composer_text = composer_input.read(cx).value();
                            let scroll_top = scroller.read(cx).logical_scroll_top();
                            probe.on_paint_commit(
                                &weak_view,
                                &composer_text,
                                scroll_top,
                                window,
                                cx,
                            );
                        },
                    )
                    .size_full(),
                ),
            );
        }

        root.into_any_element()
    }
}
