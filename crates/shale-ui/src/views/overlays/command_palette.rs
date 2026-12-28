//! The command palette: selection, drawing and running an entry.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    Pixels, SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::AppCommand;

use crate::actions::{
    ApprovePendingTool, ArchiveActiveConversation, CopyLastCodeBlock, CopyLastResponse,
    DeleteActiveConversation, DenyPendingTool, FocusComposer, IndentFolder, MoveFolderDown,
    MoveFolderUp, NextSiblingBranch, OpenInspectorRequestTab, OutdentFolder, PasteRaw,
    PrevSiblingBranch, RegenerateLastResponse, RenameActiveConversation, RevealArenaModels,
    SelectAllVisibleChats, TagActiveConversation, ToggleArchivedFilter, ToggleArenaBlindMode,
};
use crate::state::{AppMode, FolderKeyboardMove, SendMode};
use crate::theme::{ShalePalette, kbd_chip, popover_shadow};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::approval_keys::ApprovalKeyGuard;
use crate::views::{ShaleRootView, approval_args};

use super::palette_commands::{PaletteAction, PaletteEntry};

/// Height of the palette's result list when the window has room for it.
const PALETTE_LIST_MAX_HEIGHT: f32 = 430.;
/// Distance between the top of the window and the palette card.
const PALETTE_TOP_OFFSET: f32 = 96.;
const PALETTE_SEARCH_HEIGHT: f32 = 48.;
const PALETTE_FOOTER_HEIGHT: f32 = 32.;
/// Space kept below the card, including the card's own borders.
const PALETTE_BOTTOM_GAP: f32 = 16.;

/// Height limit of the result list that keeps the whole card inside the window. Rows below the
/// window's edge could be selected but not seen.
fn palette_list_max_height(viewport_height: Pixels) -> Pixels {
    let around_the_list =
        PALETTE_TOP_OFFSET + PALETTE_SEARCH_HEIGHT + PALETTE_FOOTER_HEIGHT + PALETTE_BOTTOM_GAP;
    (viewport_height - px(around_the_list)).clamp(px(0.), px(PALETTE_LIST_MAX_HEIGHT))
}

impl ShaleRootView {
    /// Index of the highlighted entry, which is the one Return runs.
    ///
    /// The list can change while the palette is open, for example when a tool call starts waiting
    /// for approval. An entry the user moved to therefore stays selected wherever it ends up, and
    /// nothing takes its place if it goes away, as the approve and deny entries do when their call
    /// ends. Before the user moves, the best match is selected, skipping entries that need an explicit
    /// choice.
    fn selected_palette_index(&self, entries: &[PaletteEntry]) -> Option<usize> {
        let Some(chosen) = &self.palette_choice else {
            return entries
                .iter()
                .position(|entry| !entry.needs_explicit_choice);
        };
        // Check the last known index first, because two rows can share a target.
        let last = self.state.command_palette_selected;
        if entries
            .get(last)
            .is_some_and(|entry| entry.action.same_target(chosen))
        {
            return Some(last);
        }
        entries
            .iter()
            .position(|entry| entry.action.same_target(chosen))
    }

    /// Names the tool call that `action` would approve or deny. The tool comes first, because a long
    /// subtitle is cut off at the end.
    pub(super) fn tool_call_subtitle(&self, action: &PaletteAction) -> Option<String> {
        let verb = action.tool_call_verb()?;
        let tool_call = self.palette_tool_call()?;
        Some(format!(
            "{verb} {} from {}",
            approval_args::visible_label(&tool_call.tool_name),
            approval_args::visible_label(&tool_call.server_id),
        ))
    }

    pub(crate) fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let entries = self.filtered_palette_entries(cx);
        let len = entries.len();
        if len == 0 {
            self.reset_palette_selection();
            return;
        }
        let next = match self.selected_palette_index(&entries) {
            Some(current) => (current as isize + delta).rem_euclid(len as isize) as usize,
            None if delta < 0 => len - 1,
            None => 0,
        };
        self.state.command_palette_selected = next;
        self.palette_choice = entries.get(next).map(|entry| entry.action.clone());
        self.palette_scrolled_to = None;
        cx.notify();
    }

    /// Returns to the default selection, as if the user had not moved yet.
    pub(crate) fn reset_palette_selection(&mut self) {
        self.state.command_palette_selected = 0;
        self.palette_choice = None;
        self.palette_scrolled_to = None;
    }

    /// Scrolls the result list so that the selected row is visible, or to the top when nothing is
    /// selected. Only acts when the selection or the height of the list has changed since the last
    /// frame, so that the user can still scroll away from the selection.
    fn reveal_palette_selection(&mut self, selected_child: Option<usize>, list_height: Pixels) {
        let target = (selected_child, list_height);
        if self.palette_scrolled_to != Some(target) {
            self.palette_scrolled_to = Some(target);
            self.palette_scroll_handle
                .scroll_to_item(selected_child.unwrap_or(0));
        }
    }

    /// Whether the selected row was completely inside the result list in the last frame.
    fn selected_palette_row_is_visible(&self) -> bool {
        let Some((Some(selected_child), _)) = self.palette_scrolled_to else {
            return false;
        };
        let list = self.palette_scroll_handle.bounds();
        // `bounds_for_item` does not include the scroll position.
        let scrolled_by = self.palette_scroll_handle.offset().y;
        let rounding = px(0.5);
        self.palette_scroll_handle
            .bounds_for_item(selected_child)
            .is_some_and(|row| {
                row.top() + scrolled_by >= list.top() - rounding
                    && row.bottom() + scrolled_by <= list.bottom() + rounding
            })
    }

    pub(crate) fn execute_selected_palette_entry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.command_palette_open {
            return;
        }
        let entries = self.filtered_palette_entries(cx);
        if entries.is_empty() {
            if let Some(palette_input) = &self.palette_input {
                self.state.command_palette_query = palette_input.read(cx).value().to_string();
            }
            self.state.command_palette_no_match_feedback = true;
            cx.notify();
            return;
        }
        self.state.command_palette_no_match_feedback = false;
        if let Some(entry) = self
            .selected_palette_index(&entries)
            .and_then(|idx| entries.get(idx))
        {
            if entry.needs_explicit_choice {
                // A key that is held down did not choose anything, for example after the press that
                // only scrolled the row into view.
                if ApprovalKeyGuard::current(cx).press_is_held() {
                    return;
                }
                // The user can scroll away from the selected row. Bring it back first, so that Enter
                // only runs what is on screen.
                if !self.selected_palette_row_is_visible() {
                    self.palette_scrolled_to = None;
                    // One press can arrive here twice, as a key event and as `PressEnter` from the
                    // search field.
                    ApprovalKeyGuard::update(cx, ApprovalKeyGuard::use_up_press);
                    cx.notify();
                    return;
                }
            }
            ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
            self.run_palette_action(entry.action.clone(), window, cx);
        }
    }

    pub(crate) fn render_command_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let filtered = self.filtered_palette_entries(cx);
        let selected_idx = self.selected_palette_index(&filtered);
        let list_max_height = palette_list_max_height(window.viewport_size().height);

        // The rows are direct children of the scrolled element, because `ScrollHandle` can only
        // scroll to those. A plain block keeps their height where a flex column would shrink them.
        let mut list = div()
            .id("palette-results-scroll")
            .role(AccessRole::ListBox)
            .aria_label("Commands")
            .test_support()
            .w_full()
            .max_h(list_max_height)
            .py(px(6.))
            .overflow_y_scroll()
            .track_scroll(&self.palette_scroll_handle);
        let mut child_count = 0usize;
        let mut selected_child = None;
        let mut last_group: Option<&'static str> = None;

        if filtered.is_empty() {
            let no_match_feedback = self.state.command_palette_no_match_feedback
                && self.palette_input().read(cx).value().as_ref()
                    == self.state.command_palette_query;
            list = list.child(if no_match_feedback {
                v_flex()
                    .id("palette-no-match-feedback")
                    .test_support()
                    .a11y_static_text("No matching command to run")
                    .mx(px(14.))
                    .my(px(14.))
                    .px(px(14.))
                    .py(px(12.))
                    .gap(px(6.))
                    .rounded(px(8.))
                    .bg(p.warning_tint(0.12))
                    .border_1()
                    .border_color(p.warning.opacity(0.45))
                    .items_center()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .small()
                                    .text_color(p.warning),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.warning_on_tint)
                                    .child("No matching command to run."),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child("Edit your search query or press Esc to close."),
                    )
            } else {
                v_flex()
                    .id("palette-empty-state")
                    .test_support()
                    .a11y_static_text("No matching commands")
                    .py(px(28.))
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child("No matching commands."),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child("Try another keyword or press Esc to close."),
                    )
            });
        } else {
            let mut header_idx = 0usize;
            for (idx, entry) in filtered.into_iter().enumerate() {
                if last_group != Some(entry.group) {
                    last_group = Some(entry.group);
                    let group_header_id = header_idx;
                    header_idx += 1;
                    list = list.child(
                        div()
                            .id(SharedString::from(format!(
                                "palette-group-header-{group_header_id}"
                            )))
                            .test_support()
                            .a11y_static_text(entry.group)
                            .px(px(14.))
                            .pt(if idx == 0 { px(4.) } else { px(10.) })
                            .pb(px(4.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .whitespace_nowrap()
                            .child(entry.group),
                    );
                    child_count += 1;
                }
                let is_selected = selected_idx == Some(idx);
                if is_selected {
                    // The first row brings the group header above it into view as well.
                    selected_child = Some(if idx == 0 { 0 } else { child_count });
                }
                child_count += 1;
                let decides_tool_call = entry.action.tool_call_verb().is_some();
                let action = entry.action.clone();
                let row_label = entry.label.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("palette-row-{idx}")))
                        .role(AccessRole::ListBoxOption)
                        .aria_selected(is_selected)
                        .when(is_selected, |this| this.aria_active_descendant())
                        .test_support()
                        .aria_label(row_label)
                        .when_some(
                            entry.subtitle.clone().filter(|_| decides_tool_call),
                            |this, subtitle| this.aria_description(subtitle),
                        )
                        .relative()
                        .cursor_pointer()
                        .h(px(36.))
                        .mx(px(6.))
                        .px(px(10.))
                        .rounded(px(6.))
                        .when(is_selected, |this| this.bg(p.elevated))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.run_palette_action(action.clone(), window, cx);
                        }))
                        .when(is_selected, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(8.))
                                    .w(px(3.))
                                    .h(px(20.))
                                    .rounded_full()
                                    .bg(p.primary),
                            )
                        })
                        .child(
                            h_flex()
                                .gap(px(9.))
                                .items_center()
                                .min_w_0()
                                .flex_1()
                                .child(Icon::new(entry.icon).small().text_color(if is_selected {
                                    p.primary
                                } else {
                                    p.muted_foreground
                                }))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(if is_selected {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(p.foreground)
                                        .truncate()
                                        // A long tool name must not squeeze out "Approve".
                                        .when(decides_tool_call, |this| this.flex_shrink_0())
                                        .child(entry.label),
                                )
                                .when_some(entry.subtitle, |this, sub| {
                                    this.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.tertiary)
                                            .truncate()
                                            .child(sub),
                                    )
                                }),
                        )
                        .when_some(entry.shortcut, |this, sc| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("palette-shortcut-{idx}")))
                                    .test_support()
                                    .a11y_static_text(sc.clone())
                                    .child(kbd_chip(sc, cx)),
                            )
                        }),
                );
            }
        }
        self.reveal_palette_selection(selected_child, list_max_height);

        div()
            .id("shale-command-palette")
            .test_support()
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(PALETTE_TOP_OFFSET))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_command_palette(window, cx);
                    this.restore_dialog_overlay_origin(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("palette-modal-card")
                    .role(AccessRole::Dialog)
                    .aria_label("Command palette")
                    .w_full()
                    .max_w(px(620.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(PALETTE_SEARCH_HEIGHT))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(
                                Icon::new(IconName::Search)
                                    .small()
                                    .text_color(p.muted_foreground),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(self.palette_input())
                                        .id("palette-search-input")
                                        .appearance(false)
                                        .aria_label("Type a command or search"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .overflow_hidden()
                            .child(list)
                            .vertical_scrollbar(&self.palette_scroll_handle),
                    )
                    .child(
                        h_flex()
                            .h(px(PALETTE_FOOTER_HEIGHT))
                            .px(px(14.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(kbd_chip("↑↓", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("navigate"),
                                    )
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("run"),
                                    )
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("close"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child("Shale Command Palette"),
                            ),
                    )
                    .focus_trap("palette-modal-card", &self.dialog_overlay_focus),
            )
    }

    pub(super) fn run_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The row can be older than the latest event, so the call it names may have been decided.
        if action.tool_call_verb().is_some() && self.palette_tool_call().is_none() {
            cx.notify();
            return;
        }
        self.close_command_palette(window, cx);
        let opens_chat = matches!(action, PaletteAction::SelectConversation(_));
        match action {
            PaletteAction::Dispatch(build) => {
                let action = build();
                // The user chose this entry by name, so it acts even with a draft in the composer,
                // where the handlers of the shortcuts leave their key to the draft. The check above
                // made sure that the first pending call is the one that the entry named.
                if action.as_any().is::<ApprovePendingTool>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.approve_first_pending_tool_call(cx);
                    return;
                }
                if action.as_any().is::<DenyPendingTool>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.deny_first_pending_tool_call(cx);
                    return;
                }
                if action.as_any().is::<FocusComposer>() {
                    self.dialog_overlay_origin = None;
                    self.focus_composer(window, cx);
                    cx.notify();
                    return;
                }
                if action.as_any().is::<RenameActiveConversation>() {
                    self.dialog_overlay_origin = None;
                    self.begin_rename_active_conversation(window, cx);
                    return;
                }
                if action.as_any().is::<DeleteActiveConversation>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.request_delete_active_conversation(window, cx);
                    return;
                }
                if action.as_any().is::<ArchiveActiveConversation>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.toggle_archive_active_conversation(window, cx);
                    return;
                }
                if action.as_any().is::<ToggleArchivedFilter>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.toggle_archived_filter(cx);
                    return;
                }
                if action.as_any().is::<TagActiveConversation>() {
                    self.dialog_overlay_origin = None;
                    self.begin_tag_active_conversation(window, cx);
                    return;
                }
                if action.as_any().is::<SelectAllVisibleChats>() {
                    self.dialog_overlay_origin = None;
                    self.select_all_visible_chats(window, cx);
                    return;
                }
                if action.as_any().is::<MoveFolderUp>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.move_focused_folder_from_palette(FolderKeyboardMove::Up, cx);
                    return;
                }
                if action.as_any().is::<MoveFolderDown>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.move_focused_folder_from_palette(FolderKeyboardMove::Down, cx);
                    return;
                }
                if action.as_any().is::<IndentFolder>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.move_focused_folder_from_palette(FolderKeyboardMove::Indent, cx);
                    return;
                }
                if action.as_any().is::<OutdentFolder>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.move_focused_folder_from_palette(FolderKeyboardMove::Outdent, cx);
                    return;
                }
                if action.as_any().is::<ToggleArenaBlindMode>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    if self.arena_shortcuts_enabled() {
                        self.state.toggle_arena_blind_mode();
                        cx.notify();
                    }
                    return;
                }
                if action.as_any().is::<RevealArenaModels>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    if self.arena_shortcuts_enabled() && self.state.is_arena_blind_hidden() {
                        self.state.reveal_arena_blind_models();
                        cx.notify();
                    }
                    return;
                }
                if action.as_any().is::<OpenInspectorRequestTab>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.open_inspector_request_tab(window, cx);
                    return;
                }
                if action.as_any().is::<RegenerateLastResponse>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.regenerate_last_response(window, cx);
                    return;
                }
                if action.as_any().is::<CopyLastResponse>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.copy_last_response(cx);
                    return;
                }
                if action.as_any().is::<CopyLastCodeBlock>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.copy_last_code_block(cx);
                    return;
                }
                if action.as_any().is::<PrevSiblingBranch>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.switch_last_sibling_branch(-1, window, cx);
                    return;
                }
                if action.as_any().is::<NextSiblingBranch>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.switch_last_sibling_branch(1, window, cx);
                    return;
                }
                // Raw paste only acts on a focused composer, so the focus stays there.
                if action.as_any().is::<PasteRaw>() {
                    self.composer_input
                        .update(cx, |input, cx| input.focus(window, cx));
                    window.dispatch_action(action, cx);
                    self.dialog_overlay_origin = None;
                } else {
                    // GPUI notes the focus now, so the action starts from the root, but it runs
                    // after the focus went back. An action that moves the focus therefore wins.
                    self.focus_handle.focus(window, cx);
                    window.dispatch_action(action, cx);
                    self.restore_dialog_overlay_origin(window, cx);
                }
                cx.notify();
                return;
            }
            PaletteAction::CyclePaneFocus { forward } => {
                if let Some((_, previous)) = self.dialog_overlay_origin.take() {
                    previous.focus(window, cx);
                }
                self.cycle_pane_focus(forward, window, cx);
                return;
            }
            PaletteAction::NewChat => {
                // Focuses the composer, which is where a new chat continues.
                self.create_new_chat(window, cx);
                self.dialog_overlay_origin = None;
                return;
            }
            PaletteAction::OpenArena => self.set_mode(AppMode::Arena, window, cx),
            PaletteAction::OpenQuickAsk => self.open_quick_ask(window, cx),
            PaletteAction::OpenGlobalSearch => self.open_global_search(window, cx),
            PaletteAction::OpenKeyboardCheatSheet => self.open_keyboard_cheatsheet(window, cx),
            PaletteAction::OpenNotificationHistory => self.open_notification_history(window, cx),
            PaletteAction::OpenSettings(tab) => {
                self.state.settings_tab = tab;
                self.set_mode(AppMode::Settings, window, cx);
            }
            PaletteAction::ToggleSidebar => {
                self.state.sidebar_collapsed = !self.state.sidebar_collapsed;
                self.persist_preferences();
            }
            PaletteAction::TogglePerfChip => {
                let next = !self.state.show_perf_chip;
                self.set_show_perf_chip(next, window, cx);
            }
            PaletteAction::ToggleReducedMotion => {
                let next = !self.state.reduced_motion;
                self.set_reduced_motion(next, cx);
                self.state.push_notification(
                    shale_core::NotificationLevel::Info,
                    "Reduced motion",
                    if next {
                        "Reduced motion enabled"
                    } else {
                        "Reduced motion disabled"
                    },
                );
            }
            PaletteAction::ToggleSendMode => {
                let next = match self.state.send_mode {
                    SendMode::EnterSends => SendMode::ModEnterSends,
                    SendMode::ModEnterSends => SendMode::EnterSends,
                };
                self.set_send_mode(next, cx);
                self.state.push_notification(
                    shale_core::NotificationLevel::Info,
                    "Send shortcut",
                    match next {
                        SendMode::EnterSends => "Enter sends · Shift+Enter newline",
                        SendMode::ModEnterSends => "Cmd/Ctrl+Enter sends · Enter newline",
                    },
                );
            }
            PaletteAction::NewWindow => {
                self.open_new_window(None, cx);
            }
            PaletteAction::OpenInNewWindow(conversation_id) => {
                self.open_new_window(Some(conversation_id), cx);
            }
            PaletteAction::ToggleDictation => self.toggle_dictation(window, cx),
            PaletteAction::ToggleReadAloud => self.toggle_read_last_response(cx),
            PaletteAction::CompactBranch => self.compact_active_branch(window, cx),
            PaletteAction::RegenerateTitle => self.regenerate_active_title(window, cx),
            PaletteAction::ToggleContextBudget => self.toggle_context_budget_popover(cx),
            PaletteAction::RateLastReply(thumb) => {
                self.rate_last_reply(thumb, window, cx);
                if self.is_rating_note_focused(window, cx) {
                    // The note field has just taken the focus and must keep it.
                    return;
                }
            }
            PaletteAction::UnloadActiveModel => {
                if let Ok(provider_id) = self.chat_request_provider(cx) {
                    self.emit_command(AppCommand::UnloadLocalModels {
                        provider_id,
                        provider: self.state.active_provider,
                        model_id: Some(self.state.active_model_id.clone()),
                    });
                }
            }
            PaletteAction::ApplyTheme(tokens) => self.apply_named_theme(tokens, cx),
            PaletteAction::MatchSystemTheme => self.set_theme_follows_system(true, cx),
            PaletteAction::SelectConversation(conversation_id) => {
                self.close_quick_ask_state(cx);
                self.state.mode = AppMode::Chat;
                self.discard_dictation_when_leaving_chat(Some(conversation_id));
                self.state.pending_create_request_id = None;
                self.emit_navigation(AppCommand::SelectConversation { conversation_id });
            }
            PaletteAction::SelectModel(provider_id, provider, model_id) => {
                if !self.refuse_choice_while_loading(cx) {
                    if self.state.quick_ask_open {
                        self.state.quick_ask.custom_model_selected = false;
                    }
                    self.state
                        .select_model_with_provider(provider_id, provider, model_id);
                    self.bind_active_conversation();
                    self.persist_preferences();
                }
            }
            PaletteAction::SelectPreset(preset_id) => {
                if let Some(preset) = self
                    .state
                    .presets
                    .iter()
                    .find(|p| p.id == preset_id)
                    .cloned()
                {
                    self.apply_preset_and_sync(&preset, window, cx);
                }
            }
        }
        // An overlay opened by the action keeps the origin and returns to it when it closes.
        // Opening Quick Ask consumes the origin, and restoring then focuses its input.
        if opens_chat {
            self.dialog_overlay_origin = None;
            self.focus_composer(window, cx);
        } else if !self.is_dialog_overlay_open() {
            self.restore_dialog_overlay_origin(window, cx);
        }
        cx.notify();
    }
}
