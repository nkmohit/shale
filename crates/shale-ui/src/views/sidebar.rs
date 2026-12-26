//! Left 240px collapsible sidebar with a labeled New Chat action, search, virtualized folder & thread CRUD, and cost meter.
//!
//! The Shale mark and name live in the title bar. This panel's first row is the new-chat action.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::spring;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ListOffset,
    ParentElement as _, SharedString, Styled as _, Window, div, list, prelude::*, px, relative,
};
use shale_core::{AppCommand, FolderId, UiLocale};

use crate::actions::NewChat;
use crate::i18n::{LocaleFormat as _, Translate as _};
use crate::motion::{SIDEBAR_COLLAPSED_WIDTH, SIDEBAR_EXPANDED_WIDTH, panel_spring};
use crate::state::{
    AppMode, SettingsTab, SidebarDisplayRow, SidebarEmptyState, SidebarFocusTarget, SidebarSection,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, clamp_ui_font_scale,
    focus_ring_inset_shadow, tabular_mono_features, text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::folder_setup::render_folder_row_buttons;
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, SidebarListSyncKey, keyed_focus_handle};

/// Font-scale-aware typography and row layout metrics for the left sidebar.
///
/// All text sizes and vertical row/container dimensions scale proportionally with
/// `ui_font_scale` (`0.85..=1.40`) so conversation titles, timestamps, section
/// headers, folder labels, and spend footer text stay legible without vertical
/// clipping inside virtualized [`gpui_kit::ListState`] rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarMetrics {
    /// Clamped UI zoom factor (`0.85..=1.40`).
    pub scale: f32,
    /// Conversation title and "New Chat" action label font size (base `13.0px`).
    pub title_font_px: f32,
    /// Folder name and monthly spend USD amount font size (base `12.5px`).
    pub folder_font_px: f32,
    /// Section headers, timestamps, folder item counts, and footer label font size (base `11.0px`).
    pub meta_font_px: f32,
    /// Conversation row and "New Chat" button height (base `30.0px`, compact `24.0px`).
    pub row_height_px: f32,
    /// Folder row height (base `28.0px`, compact `24.0px`).
    pub folder_height_px: f32,
    /// Top padding above group section headers (base `14.0px`, compact `10.0px`).
    pub section_pt_px: f32,
    /// Bottom padding below group section headers (base `4.0px`).
    pub section_pb_px: f32,
    /// Active thread left accent bar height (base `18.0px`, compact `16.0px`).
    pub active_bar_height_px: f32,
    /// Vertical offset centering the active thread accent bar within [`Self::row_height_px`].
    pub active_bar_top_px: f32,
    /// Square hit-target size for conversation row `...` menu button (base `24.0px`).
    pub thread_menu_button_px: f32,
    /// Square hit-target size for folder hover action buttons (base `24.0px`).
    pub folder_action_button_px: f32,
    /// Top padding for the New Chat action row (base `8.0px`).
    pub header_pt_px: f32,
    /// Bottom padding for the New Chat action row (base `4.0px`).
    pub header_pb_px: f32,
    /// Top padding for the sidebar search input wrapper (base `8.0px`).
    pub search_pt_px: f32,
    /// Bottom padding for the sidebar search input wrapper (base `6.0px`).
    pub search_pb_px: f32,
    /// Bottom padding inside the virtualized list viewport (base `12.0px`).
    pub list_pb_px: f32,
    /// Vertical padding for inline create/rename input containers (base `4.0px` / `3.0px`).
    pub inline_input_py_px: f32,
    /// Minimum height for the sidebar footer spend meter + Settings bar (base `60.0px`).
    pub footer_min_height_px: f32,
    /// Top padding for the sidebar footer (base `8.0px`).
    pub footer_pt_px: f32,
    /// Bottom padding for the sidebar footer (base `12.0px`).
    pub footer_pb_px: f32,
    /// Gap between the spend header row and progress bar (base `4.0px`).
    pub footer_gap_px: f32,
    /// Height of the monthly spend progress bar track (base `3.0px`).
    pub spend_bar_height_px: f32,
}

impl SidebarMetrics {
    /// Base font size for conversation titles and the New Chat label at `100%`.
    pub const BASE_TITLE_FONT_PX: f32 = 13.0;
    /// Base font size for folder names and the monthly spend amount at `100%`.
    pub const BASE_FOLDER_FONT_PX: f32 = 12.5;
    /// Base font size for group headers, timestamps, folder counts, and footer labels at `100%`.
    pub const BASE_META_FONT_PX: f32 = 11.0;

    /// Computes scaled sidebar typography and row metrics for the given density and UI zoom scale.
    #[must_use]
    pub fn new(compact: bool, ui_font_scale: f32) -> Self {
        let scale = clamp_ui_font_scale(ui_font_scale);
        let title_font_px = Self::BASE_TITLE_FONT_PX * scale;
        let folder_font_px = Self::BASE_FOLDER_FONT_PX * scale;
        let meta_font_px = Self::BASE_META_FONT_PX * scale;

        let base_row_h = if compact { 24.0 } else { 30.0 };
        let base_folder_h = if compact { 24.0 } else { 28.0 };
        let base_section_pt = if compact { 10.0 } else { 14.0 };
        let base_active_bar_h = if compact { 16.0 } else { 18.0 };

        // Guarantee rows always clear rendered single-line text + border chrome without clipping.
        let min_title_row_h = (title_font_px * 1.75).ceil();
        let min_folder_row_h = (folder_font_px * 1.75).ceil();

        let row_height_px = (base_row_h * scale).ceil().max(min_title_row_h);
        let folder_height_px = (base_folder_h * scale).ceil().max(min_folder_row_h);
        let section_pt_px = (base_section_pt * scale).round();
        let section_pb_px = (4.0 * scale).round().max(3.0);
        let active_bar_height_px = (base_active_bar_h * scale).round().min(row_height_px - 4.0);
        let active_bar_top_px = ((row_height_px - active_bar_height_px) * 0.5)
            .floor()
            .max(2.0);
        // Never below the smallest pointer target, unless the row itself is lower.
        let min_target_px = f32::from(MIN_POINTER_TARGET);
        let pointer_target_px = (min_target_px * scale).round().max(min_target_px);
        let thread_menu_button_px = pointer_target_px.min(row_height_px);
        let folder_action_button_px = pointer_target_px.min(folder_height_px);
        let header_pt_px = (8.0 * scale).round();
        let header_pb_px = (4.0 * scale).round().max(3.0);
        let search_pt_px = (8.0 * scale).round();
        let search_pb_px = (6.0 * scale).round();
        let list_pb_px = (12.0 * scale).round();
        let inline_input_py_px = (3.0 * scale).round().max(3.0);
        let footer_pt_px = (8.0 * scale).round();
        let footer_pb_px = (12.0 * scale).round();
        let footer_gap_px = (4.0 * scale).round().max(3.0);
        let spend_bar_height_px = (3.0 * scale).round().max(3.0);
        let footer_min_height_px = (60.0 * scale).ceil();

        Self {
            scale,
            title_font_px,
            folder_font_px,
            meta_font_px,
            row_height_px,
            folder_height_px,
            section_pt_px,
            section_pb_px,
            active_bar_height_px,
            active_bar_top_px,
            thread_menu_button_px,
            folder_action_button_px,
            header_pt_px,
            header_pb_px,
            search_pt_px,
            search_pb_px,
            list_pb_px,
            inline_input_py_px,
            footer_min_height_px,
            footer_pt_px,
            footer_pb_px,
            footer_gap_px,
            spend_bar_height_px,
        }
    }

    /// Quantized scale key in thousandths (`1000` = `100%`, `1400` = `140%`) for list sync checks.
    #[must_use]
    pub fn scale_milli(&self) -> u32 {
        (self.scale * 1000.0).round() as u32
    }
}

impl ShaleRootView {
    pub(crate) fn sync_sidebar_list_state(&mut self, row_count: usize) {
        let metrics = SidebarMetrics::new(self.state.compact_density, self.state.ui_font_scale);
        let prev = &self.sidebar_list_sync_key;
        let unchanged = prev.cache_rebuilds == self.state.sidebar_cache_rebuilds()
            && prev.row_count == row_count
            && prev.search_query == self.state.sidebar_search_query
            && prev.compact_density == self.state.compact_density
            && prev.ui_font_scale_milli == metrics.scale_milli()
            && prev.active_thread_menu_id == self.state.active_thread_menu_id
            && prev.renaming_conversation_id == self.state.renaming_conversation_id
            && prev.renaming_folder_id == self.state.renaming_folder_id;
        if unchanged {
            return;
        }
        let next_key = SidebarListSyncKey {
            cache_rebuilds: self.state.sidebar_cache_rebuilds(),
            row_count,
            search_query: self.state.sidebar_search_query.clone(),
            compact_density: self.state.compact_density,
            ui_font_scale_milli: metrics.scale_milli(),
            active_thread_menu_id: self.state.active_thread_menu_id,
            renaming_conversation_id: self.state.renaming_conversation_id,
            renaming_folder_id: self.state.renaming_folder_id,
        };

        let row_h = px(metrics.row_height_px);
        let old_count = self.sidebar_list_state.item_count();
        let search_changed = next_key.search_query != prev.search_query;

        if search_changed || old_count == 0 || row_count == 0 {
            self.sidebar_list_state
                .reset_with_uniform_height(row_count, row_h);
        } else if row_count == old_count {
            self.sidebar_list_state.remeasure();
        } else {
            let prev_scroll = self.sidebar_list_state.logical_scroll_top();
            if row_count > old_count {
                self.sidebar_list_state
                    .splice(old_count..old_count, row_count - old_count);
            } else {
                self.sidebar_list_state.splice(row_count..old_count, 0);
            }
            self.sidebar_list_state.remeasure();
            if prev_scroll.item_ix >= row_count {
                self.sidebar_list_state.scroll_to(ListOffset {
                    item_ix: row_count - 1,
                    offset_in_item: px(0.),
                });
            }
        }
        self.sidebar_list_sync_key = next_key;
    }

    pub(crate) fn render_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        let mono = cx.theme().mono_font_family.clone();
        let metrics = SidebarMetrics::new(self.state.compact_density, self.state.ui_font_scale);
        let row_h = px(metrics.row_height_px);
        let reduced_motion = self.is_reduced_motion(cx);
        let target_width = if self.state.sidebar_collapsed {
            SIDEBAR_COLLAPSED_WIDTH
        } else {
            SIDEBAR_EXPANDED_WIDTH
        };
        let sidebar_width = spring(
            "shale-sidebar-width",
            target_width,
            panel_spring(reduced_motion),
            window,
            cx,
        )
        .clamp(SIDEBAR_COLLAPSED_WIDTH, SIDEBAR_EXPANDED_WIDTH);

        if self.state.sidebar_collapsed {
            return v_flex()
                .id("shale-sidebar-collapsed")
                .role(AccessRole::Group)
                .test_support()
                .aria_label(l.t("sidebar-collapsed"))
                .w(px(sidebar_width))
                .h_full()
                .flex_shrink_0()
                .overflow_hidden()
                .bg(p.surface)
                .border_r_1()
                .border_color(p.border)
                .py(px(10.))
                .items_center()
                .justify_between()
                .child(
                    v_flex()
                        .gap(px(10.))
                        .items_center()
                        .child(
                            Button::new("rail-new-chat")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .accessibility_label(l.t("new-chat"))
                                .tooltip_with_action(l.t("new-chat"), &NewChat, Some("Shale"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.create_new_chat(window, cx);
                                })),
                        )
                        .child(
                            Button::new("rail-search")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Search)
                                .accessibility_label(l.t("sidebar-search-all"))
                                .tooltip(l.t("sidebar-search-all"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_global_search(window, cx);
                                })),
                        )
                        .child(
                            v_flex()
                                .gap(px(2.))
                                .items_center()
                                .child(
                                    Button::new("rail-arena")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::LayoutDashboard)
                                        .accessibility_label(match self.state.arena_mark() {
                                            Some(mark) => {
                                                format!(
                                                    "{}, {}",
                                                    l.t("sidebar-arena-mode"),
                                                    mark.arena_label()
                                                )
                                            }
                                            None => l.t("sidebar-arena-mode").to_string(),
                                        })
                                        .tooltip(l.t("sidebar-arena-mode"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.set_mode(AppMode::Arena, window, cx);
                                        })),
                                )
                                .children(self.state.arena_mark().map(|mark| {
                                    mark.render("rail-arena-activity", mark.arena_label(), p)
                                })),
                        )
                        .children(self.render_rail_activity(cx)),
                )
                .child(
                    Button::new("rail-settings")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Settings)
                        .accessibility_label(l.t("mode-settings"))
                        .tooltip(l.t("mode-settings"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_mode(AppMode::Settings, window, cx);
                        })),
                )
                .into_any_element();
        }

        let rows = self.state.sidebar_display_rows();
        self.sync_sidebar_list_state(rows.len());

        let empty_state = self
            .state
            .sidebar_empty_state()
            .map(|reason| self.render_sidebar_empty_state(reason, p, cx));

        let view = cx.entity();
        let list_el = list(self.sidebar_list_state.clone(), move |ix, window, cx| {
            render_sidebar_row(&view, &rows, ix, window, cx)
        })
        .size_full()
        .pb(px(metrics.list_pb_px));

        let spend = self.state.monthly_cost_summary().total_cost_usd;
        let budget = self.state.monthly_budget_usd;
        let spend_pct = if budget > 0.0 && budget.is_finite() {
            (spend / budget) * 100.0
        } else {
            0.0
        };
        let ratio = if budget > 0.0 && budget.is_finite() {
            (spend / budget).clamp(0.04, 1.0) as f32
        } else {
            0.0
        };
        let spend_status = self.state.monthly_spend_status();
        let (spend_bar_color, spend_status_label) = match spend_status {
            shale_core::SpendStatus::Ok => (p.primary, l.t("sidebar-spend-ok")),
            shale_core::SpendStatus::SoftLimitReached => (p.warning, l.t("sidebar-spend-warning")),
            shale_core::SpendStatus::HardLimitReached => (p.danger, l.t("sidebar-spend-over")),
        };
        let unknown_costs = self.state.monthly_unknown_costs();
        let mut spend_aria = l.t_with(
            "sidebar-spend",
            &[
                ("spent", l.usd(spend).into()),
                ("budget", l.usd(budget).into()),
                ("percent", l.percent(spend_pct).into()),
                ("status", spend_status_label.as_ref().into()),
            ],
        );
        if let Some(note) = shale_core::unknown_cost_note(unknown_costs) {
            spend_aria = format!("{spend_aria}. {note}").into();
        }
        let known_spend = if unknown_costs == 0 {
            l.usd(spend)
        } else {
            format!("{} + unknown", l.usd(spend))
        };

        v_flex()
            .id("shale-sidebar")
            .role(AccessRole::Region)
            .test_support()
            .aria_label(l.t("sidebar-label"))
            .w(px(sidebar_width))
            .h_full()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(p.surface)
            .border_r_1()
            .border_color(p.border)
            .child(
                // Primary action sits directly under the title-bar brand.
                // 12px horizontal padding, 8px top padding, 6px radius — the
                // gpui.rs example card spacing, stretched to the panel width.
                h_flex()
                    .px(px(12.))
                    .pt(px(metrics.header_pt_px))
                    .pb(px(metrics.header_pb_px))
                    .gap(px(4.))
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Button::new("sidebar-new-chat")
                            .ghost()
                            .small()
                            .flex_1()
                            .h(row_h)
                            .rounded(px(6.))
                            .justify_start()
                            .accessibility_label(l.t("new-chat"))
                            .tooltip_with_action(l.t("new-chat"), &NewChat, Some("Shale"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_new_chat(window, cx);
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_start()
                                    .gap(px(8.))
                                    .child(Icon::new(IconName::Plus).xsmall())
                                    .child(
                                        div()
                                            .id("sidebar-new-chat-label")
                                            .test_support()
                                            .text_size(px(metrics.title_font_px))
                                            .font_weight(FontWeight::MEDIUM)
                                            .whitespace_nowrap()
                                            .child(l.t("sidebar-new-chat")),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("sidebar-add-folder")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Folder)
                            .accessibility_label(l.t("new-folder"))
                            .tooltip(l.t("new-folder"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.state.creating_folder = !this.state.creating_folder;
                                this.state.bump_sidebar_generation();
                                if this.state.creating_folder {
                                    let input = this.ensure_new_folder_input(window, cx);
                                    input.update(cx, |s, cx| s.focus(window, cx));
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                // Search input locked to the same 12px left edge. No key chip:
                // this field filters the list, and global search has no shortcut.
                div()
                    .px(px(12.))
                    .pt(px(metrics.search_pt_px))
                    .pb(px(metrics.search_pb_px))
                    .flex_shrink_0()
                    .child(
                        Input::new(&self.sidebar_search_input)
                            .id("sidebar-search")
                            .small()
                            .prefix(Icon::new(IconName::Search).xsmall().text_color(p.tertiary))
                            .aria_label(l.t("sidebar-filter")),
                    ),
            )
            // Sits above the list instead of replacing it: folder rows and the new-folder
            // input can still be present when no conversation is.
            .children(empty_state)
            .child(
                // Virtualized scrollable conversation list
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("sidebar-thread-scroll")
                            .role(AccessRole::List)
                            .aria_label(l.t("sidebar-list"))
                            .track_focus(&self.sidebar_list_focus)
                            .size_full()
                            .child(list_el),
                    )
                    .child(
                        div().absolute().inset_0().child(
                            Scrollbar::vertical(&self.sidebar_list_state)
                                .id("sidebar-thread-scrollbar")
                                .viewport_from_layout(),
                        ),
                    ),
            )
            .child(
                // Footer monthly spend meter + Settings button
                h_flex()
                    .id("sidebar-footer")
                    .test_support()
                    .min_h(px(metrics.footer_min_height_px))
                    .px(px(12.))
                    .pt(px(metrics.footer_pt_px))
                    .pb(px(metrics.footer_pb_px))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .flex_shrink_0()
                    .child({
                        let cost_focus = keyed_focus_handle("focus-sidebar-cost-meter", window, cx);
                        v_flex()
                            .id("sidebar-cost-meter")
                            .role(AccessRole::Button)
                            .test_support()
                            .aria_label(spend_aria)
                            .track_focus(&cost_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .cursor_pointer()
                            .flex_1()
                            .min_w_0()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(gpui_kit::transparent_black())
                            .shale_focus_ring(p)
                            .gap(px(metrics.footer_gap_px))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.state.settings_tab = SettingsTab::UsageCost;
                                this.set_mode(AppMode::Settings, window, cx);
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .id("sidebar-cost-label")
                                            .test_support()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(metrics.meta_font_px))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .child(l.t("sidebar-this-month")),
                                    )
                                    .child(
                                        div()
                                            .id("sidebar-cost-value")
                                            .test_support()
                                            .text_size(px(metrics.folder_font_px))
                                            .font_family(mono)
                                            .font_features(tabular_mono_features())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(
                                                if spend_status == shale_core::SpendStatus::Ok {
                                                    p.foreground
                                                } else {
                                                    spend_bar_color
                                                },
                                            )
                                            .whitespace_nowrap()
                                            .flex_shrink_0()
                                            .child(known_spend),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(metrics.spend_bar_height_px))
                                    .rounded_full()
                                    .bg(p.border_subtle)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .id("sidebar-cost-meter-fill")
                                            .test_support()
                                            .h_full()
                                            .w(relative(ratio))
                                            .bg(spend_bar_color),
                                    ),
                            )
                    })
                    .child(
                        Button::new("sidebar-settings")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Settings)
                            .accessibility_label(l.t("titlebar-open-settings"))
                            .tooltip(l.t("mode-settings"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_mode(AppMode::Settings, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_sidebar_empty_state(
        &self,
        reason: SidebarEmptyState,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.state.language;
        let (id, title, hint) = match reason {
            SidebarEmptyState::NoConversations => (
                "sidebar-empty-state",
                l.t("sidebar-empty"),
                l.t("sidebar-empty-hint"),
            ),
            SidebarEmptyState::NoMatches => (
                "sidebar-no-matches",
                l.t_with(
                    "sidebar-no-matches",
                    &[("query", self.state.sidebar_search_query.trim().into())],
                ),
                l.t("sidebar-no-matches-hint"),
            ),
        };

        let ui = UiFontScale::from_app(cx);
        v_flex()
            .id(id)
            .role(AccessRole::Group)
            .test_support()
            .aria_label(format!("{title}. {hint}"))
            // Laid out at the resting width and clipped by the sidebar, so the text does not
            // rewrap on every frame while the sidebar animates open.
            .w(px(SIDEBAR_EXPANDED_WIDTH))
            .flex_shrink_0()
            .px(px(16.))
            .py(px(16.))
            .gap(px(6.))
            .items_center()
            .text_center()
            .child(
                // A pasted query can be arbitrarily long, so cap how far it can push the list.
                div()
                    .w_full()
                    .text_size(ui.px(13.))
                    .text_color(p.muted_foreground)
                    .line_clamp(3)
                    .text_ellipsis()
                    .child(title),
            )
            .child(
                div()
                    .w_full()
                    .text_size(ui.px(11.5))
                    .text_color(p.tertiary)
                    .child(hint),
            )
            .when(reason == SidebarEmptyState::NoMatches, |this| {
                this.child(
                    Button::new("sidebar-clear-search")
                        .outline()
                        .xsmall()
                        .label(l.t("sidebar-clear-search"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_sidebar_search(window, cx);
                        })),
                )
            })
            .into_any_element()
    }
}

/// Id of a row's focus handle. It names the item and not its position, so that a focused row
/// keeps the focus when the list is reordered.
fn sidebar_focus_id(part: &'static str, id: uuid::Uuid) -> (&'static str, u64) {
    (part, crate::views::rich_blocks::uuid_element_key(id, 0))
}

/// Heading of a section in the chosen language. The headings that have no translation yet
/// stay in English.
fn section_heading(l: UiLocale, section: SidebarSection) -> SharedString {
    match section {
        SidebarSection::Pinned => l.t("sidebar-pinned"),
        SidebarSection::Today => l.t("sidebar-today"),
        SidebarSection::Yesterday => l.t("sidebar-yesterday"),
        _ => section.label().into(),
    }
}

fn render_sidebar_row(
    view: &Entity<ShaleRootView>,
    rows: &[SidebarDisplayRow],
    ix: usize,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let Some(row) = rows.get(ix) else {
        return div().into_any_element();
    };

    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let root = view.read(cx);
    let l = root.state.language;
    let metrics = SidebarMetrics::new(root.state.compact_density, root.state.ui_font_scale);
    let row_h = px(metrics.row_height_px);
    let folder_h = px(metrics.folder_height_px);
    let section_pt = px(metrics.section_pt_px);
    let section_pb = px(metrics.section_pb_px);
    let active_bar_top = px(metrics.active_bar_top_px);
    let active_bar_h = px(metrics.active_bar_height_px);

    match row {
        SidebarDisplayRow::CreateFolderInput => {
            let new_folder_input = root.new_folder_input().clone();
            let view_confirm = view.clone();
            let view_cancel = view.clone();
            h_flex()
                .id("sidebar-create-folder-row")
                .role(AccessRole::Group)
                .test_support()
                .aria_label(l.t("sidebar-create-folder"))
                .mx(px(8.))
                .mt(px(4.))
                .px(px(6.))
                .py(px(metrics.inline_input_py_px))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(p.popover)
                .border_1()
                .border_color(p.primary)
                .items_center()
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&new_folder_input)
                            .id("sidebar-new-folder-input")
                            .appearance(false)
                            .small()
                            .aria_label(l.t("sidebar-folder-name")),
                    ),
                )
                .child(
                    Button::new("sidebar-create-folder-confirm")
                        .ghost()
                        .xsmall()
                        .min_w(MIN_POINTER_TARGET)
                        .min_h(MIN_POINTER_TARGET)
                        .icon(IconName::Check)
                        .accessibility_label(l.t("sidebar-create-folder-confirm"))
                        .on_click(move |_, window, cx| {
                            view_confirm.update(cx, |this, cx| {
                                this.submit_new_folder(window, cx);
                            });
                        }),
                )
                .child(
                    Button::new("sidebar-create-folder-cancel")
                        .ghost()
                        .xsmall()
                        .min_w(MIN_POINTER_TARGET)
                        .min_h(MIN_POINTER_TARGET)
                        .icon(IconName::Close)
                        .accessibility_label(l.t("sidebar-create-folder-cancel"))
                        .on_click(move |_, _, cx| {
                            view_cancel.update(cx, |this, cx| {
                                this.state.creating_folder = false;
                                this.state.bump_sidebar_generation();
                                cx.notify();
                            });
                        }),
                )
                .into_any_element()
        }
        SidebarDisplayRow::SectionHeader(section) => {
            let heading = section_heading(l, *section);
            div()
                .id(SharedString::from(format!("sidebar-section-header-{ix}")))
                .test_support()
                .a11y_static_text(heading.clone())
                .px(px(12.))
                .pt(section_pt)
                .pb(section_pb)
                .text_size(px(metrics.meta_font_px))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.tertiary)
                .whitespace_nowrap()
                .child(heading)
                .into_any_element()
        }
        SidebarDisplayRow::FoldersHeader => {
            let view_add = view.clone();
            h_flex()
                .id("sidebar-folders-header")
                .test_support()
                .role(AccessRole::Group)
                .aria_label(l.t("sidebar-folders-label"))
                .px(px(12.))
                .pt(section_pt)
                .pb(section_pb)
                .items_center()
                .justify_between()
                .child(
                    div()
                        .id("sidebar-folders-header-label")
                        .test_support()
                        .text_size(px(metrics.meta_font_px))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child(l.t("sidebar-folders")),
                )
                .child(
                    Button::new("sidebar-folders-plus")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .accessibility_label(l.t("sidebar-add-folder"))
                        .tooltip(l.t("new-folder"))
                        .on_click(move |_, window, cx| {
                            view_add.update(cx, |this, cx| {
                                this.state.creating_folder = true;
                                this.state.bump_sidebar_generation();
                                let input = this.ensure_new_folder_input(window, cx);
                                input.update(cx, |s, cx| s.focus(window, cx));
                                cx.notify();
                            });
                        }),
                )
                .into_any_element()
        }
        SidebarDisplayRow::Folder {
            folder_index,
            folder_id,
            name,
            item_count,
            collapsed,
        } => {
            let f_idx = *folder_index;
            let folder_id = *folder_id;
            let count = *item_count;
            let collapsed = *collapsed;
            let folder_name: SharedString = name.as_str().into();
            let is_kbd_focused =
                root.state.sidebar_focus == Some(SidebarFocusTarget::Folder(folder_id));
            // An open folder shows the marks on its rows.
            let mark = collapsed
                .then(|| root.state.folder_mark(folder_id))
                .flatten();
            let root_list_focused = root.sidebar_list_focus.is_focused(window);
            let is_renaming_folder = root.state.renaming_folder_id == Some(folder_id);

            if is_renaming_folder {
                let rename_input = root.rename_input().clone();
                let view_confirm = view.clone();
                return h_flex()
                    .mx(px(6.))
                    .px(px(6.))
                    .py(px(metrics.inline_input_py_px))
                    .gap(px(4.))
                    .rounded(px(6.))
                    .bg(p.elevated)
                    .border_1()
                    .border_color(p.primary)
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&rename_input)
                                .id("sidebar-folder-rename-input")
                                .appearance(false)
                                .small()
                                .aria_label(l.t("sidebar-rename-folder")),
                        ),
                    )
                    .child(
                        Button::new("sidebar-folder-rename-confirm")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::Check)
                            .accessibility_label(l.t("sidebar-rename-folder-confirm"))
                            .on_click(move |_, window, cx| {
                                view_confirm.update(cx, |this, cx| {
                                    this.submit_rename(window, cx);
                                });
                            }),
                    )
                    .into_any_element();
            }

            let folder_group: SharedString = format!("sidebar-folder-grp-{f_idx}").into();
            let folder_focus = keyed_focus_handle(
                sidebar_focus_id("focus-sidebar-folder", folder_id.as_uuid()),
                window,
                cx,
            );
            let rename_focus = keyed_focus_handle(
                sidebar_focus_id("focus-sidebar-folder-rename", folder_id.as_uuid()),
                window,
                cx,
            );
            let delete_focus = keyed_focus_handle(
                sidebar_focus_id("focus-sidebar-folder-delete", folder_id.as_uuid()),
                window,
                cx,
            );
            let (folder_row_buttons, has_focused_button) = render_folder_row_buttons(
                view,
                f_idx,
                (folder_id, name.as_str()),
                &folder_group,
                px(metrics.folder_action_button_px),
                window,
                cx,
            );
            let has_focused_button = window.last_input_was_keyboard()
                && (has_focused_button
                    || rename_focus.is_focused(window)
                    || delete_focus.is_focused(window));
            let view_toggle = view.clone();
            let view_rename = view.clone();
            let view_delete = view.clone();

            let row = div()
                .id(SharedString::from(format!("sidebar-folder-{f_idx}")))
                .role(AccessRole::ListItem)
                .aria_expanded(!collapsed)
                .when(is_kbd_focused && root_list_focused, |this| {
                    this.aria_active_descendant()
                })
                .group(folder_group.clone())
                .test_support()
                .aria_label(match mark {
                    Some(mark) => SharedString::from(format!("{folder_name}, {}", mark.label())),
                    None => folder_name.clone(),
                })
                .track_focus(&folder_focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .h(folder_h)
                .mx(px(6.))
                .px(px(6.))
                .rounded(px(6.))
                .border_1()
                .border_color(if is_kbd_focused {
                    p.primary
                } else {
                    gpui_kit::transparent_black()
                })
                .when(is_kbd_focused, |this| {
                    this.bg(p.sidebar_hover).shadow(focus_ring_inset_shadow(p))
                })
                .hover(|s| s.bg(p.sidebar_hover))
                .shale_focus_ring(p)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(4.))
                .on_click(move |_, window, cx| {
                    view_toggle.update(cx, |this, cx| {
                        this.state.toggle_sidebar_folder(folder_id);
                        this.state
                            .focus_sidebar_row(SidebarFocusTarget::Folder(folder_id));
                        this.sidebar_list_focus.focus(window, cx);
                        cx.notify();
                    });
                })
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .min_w_0()
                        .flex_1()
                        .child(
                            Icon::new(if collapsed {
                                IconName::Folder
                            } else {
                                IconName::FolderOpen
                            })
                            .xsmall()
                            .text_color(p.muted_foreground),
                        )
                        .child(
                            div()
                                .id(("sidebar-folder-name", f_idx))
                                .test_support()
                                .min_w_0()
                                .text_size(px(metrics.folder_font_px))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .truncate()
                                .child(folder_name.clone()),
                        ),
                )
                .child(
                    h_flex()
                        .relative()
                        .h_full()
                        .gap(px(4.))
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            // Lies over the end of the name, which has the whole row while the
                            // buttons are invisible.
                            h_flex()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .right_full()
                                .gap(px(4.))
                                .px(px(4.))
                                .items_center()
                                .when(has_focused_button, |this| this.bg(p.sidebar_hover))
                                .group_hover(folder_group.clone(), |s| s.bg(p.sidebar_hover))
                                .children(folder_row_buttons)
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "sidebar-folder-rename-{f_idx}"
                                        )))
                                        .role(AccessRole::Button)
                                        .test_support()
                                        .aria_label(l.t_with(
                                            "sidebar-rename-folder-index",
                                            &[("name", folder_name.as_ref().into())],
                                        ))
                                        .track_focus(&rename_focus)
                                        .tab_index(0)
                                        .tab_stop(true)
                                        .cursor_pointer()
                                        .w(px(metrics.folder_action_button_px))
                                        .h(px(metrics.folder_action_button_px))
                                        .rounded(px(4.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .opacity(0.0)
                                        .group_hover(folder_group.clone(), |s| s.opacity(1.0))
                                        .hover(|s| s.bg(p.elevated))
                                        .focus_visible(|s| {
                                            s.opacity(1.0).border_1().border_color(p.primary)
                                        })
                                        .on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            view_rename.update(cx, |this, cx| {
                                                this.begin_sidebar_rename(
                                                    SidebarFocusTarget::Folder(folder_id),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        })
                                        .child(
                                            Icon::new(IconName::Ellipsis)
                                                .xsmall()
                                                .text_color(p.muted_foreground),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "sidebar-folder-delete-{f_idx}"
                                        )))
                                        .role(AccessRole::Button)
                                        .test_support()
                                        .aria_label(l.t_with(
                                            "sidebar-delete-folder-index",
                                            &[("name", folder_name.as_ref().into())],
                                        ))
                                        .tooltip(text_tooltip(l.t_with(
                                            "sidebar-delete-folder-index",
                                            &[("name", folder_name.as_ref().into())],
                                        )))
                                        .track_focus(&delete_focus)
                                        .tab_index(0)
                                        .tab_stop(true)
                                        .cursor_pointer()
                                        .w(px(metrics.folder_action_button_px))
                                        .h(px(metrics.folder_action_button_px))
                                        .rounded(px(4.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .opacity(0.0)
                                        .group_hover(folder_group, |s| s.opacity(1.0))
                                        .hover(|s| s.bg(p.danger.opacity(0.16)))
                                        .focus_visible(|s| {
                                            s.opacity(1.0).border_1().border_color(p.primary)
                                        })
                                        .on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            view_delete.update(cx, |this, cx| {
                                                // The focused icon goes away with its folder, and keys
                                                // would then reach nothing until the next click.
                                                this.sidebar_list_focus.focus(window, cx);
                                                this.state.folders.retain(|f| f.id != folder_id);
                                                for c in &mut this.state.conversations {
                                                    if c.folder_id == Some(folder_id) {
                                                        c.folder_id = None;
                                                    }
                                                }
                                                this.state.bump_sidebar_generation();
                                                this.emit_command(AppCommand::DeleteFolder {
                                                    folder_id,
                                                });
                                                cx.notify();
                                            });
                                        })
                                        .child(
                                            Icon::new(IconName::Delete)
                                                .xsmall()
                                                .text_color(p.danger),
                                        ),
                                ),
                        )
                        .children(mark.map(|mark| {
                            mark.render(("sidebar-folder-activity", f_idx), mark.label(), p)
                        }))
                        .child(
                            div()
                                .id(SharedString::from(format!("sidebar-folder-count-{f_idx}")))
                                .test_support()
                                .text_size(px(metrics.meta_font_px))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .flex_shrink_0()
                                .child(format!("{count}")),
                        ),
                );
            // A list item is only as wide as its content.
            v_flex().w_full().child(row).into_any_element()
        }
        SidebarDisplayRow::Conversation {
            conversation_index,
            conversation_id,
            flat_index,
            is_today,
            in_folder,
        } => {
            let conv = root
                .state
                .conversations
                .get(*conversation_index)
                .filter(|c| c.id == *conversation_id)
                .or_else(|| {
                    root.state
                        .conversations
                        .iter()
                        .find(|c| c.id == *conversation_id)
                });
            let Some(conv) = conv else {
                return div().into_any_element();
            };

            let conv_id = conv.id;
            let row_idx = *flat_index;
            let root_list_focused = root.sidebar_list_focus.is_focused(window);
            let active_id = root.state.active_tree.as_ref().map(|t| t.conversation().id);
            let active_leaf = root
                .state
                .active_tree
                .as_ref()
                .and_then(|t| t.conversation().active_leaf);
            let is_active = active_id == Some(conv_id);
            let is_kbd_focused =
                root.state.sidebar_focus == Some(SidebarFocusTarget::Conversation(conv_id));
            let mark = root.state.conversation_mark(conv_id);
            let is_menu_open = root.state.active_thread_menu_id == Some(conv_id);
            let is_renaming = root.state.renaming_conversation_id == Some(conv_id);
            let is_pinned = conv.pinned;
            let current_folder = conv.folder_id;
            let title: SharedString = conv.title.as_str().into();
            let actions_label =
                l.t_with("sidebar-thread-actions", &[("name", title.as_ref().into())]);
            // Taken at render time: a cached label would stay at "now" until the list changes.
            let rel = l.relative_time(conv.updated_at, chrono::Utc::now());
            let row_group: SharedString = format!("sidebar-row-grp-{row_idx}").into();
            let tray_focus =
                (is_menu_open && !is_renaming).then(|| root.sidebar_tray_focus.clone());
            let folders_snapshot: Vec<(FolderId, String)> = if is_menu_open && !is_renaming {
                root.state
                    .folders
                    .iter()
                    .map(|f| (f.id, f.name.clone()))
                    .collect()
            } else {
                Vec::new()
            };
            let menu_title = (is_menu_open && !is_renaming).then(|| title.clone());

            let row_main = if is_renaming {
                let rename_input = root.rename_input().clone();
                let view_confirm = view.clone();
                let view_cancel = view.clone();
                h_flex()
                    .mx(px(6.))
                    .px(px(4.))
                    .py(px(metrics.inline_input_py_px))
                    .gap(px(4.))
                    .items_center()
                    .rounded(px(6.))
                    .bg(p.elevated)
                    .border_1()
                    .border_color(p.primary)
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&rename_input)
                                .id("sidebar-rename-input")
                                .appearance(false)
                                .small()
                                .aria_label(l.t("sidebar-rename-chat")),
                        ),
                    )
                    .child(
                        Button::new("sidebar-rename-confirm")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::Check)
                            .accessibility_label(l.t("sidebar-rename-chat-save"))
                            .on_click(move |_, window, cx| {
                                view_confirm.update(cx, |this, cx| {
                                    this.submit_rename(window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("sidebar-rename-cancel")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::Close)
                            .accessibility_label(l.t("sidebar-rename-chat-cancel"))
                            .on_click(move |_, window, cx| {
                                view_cancel.update(cx, |this, cx| {
                                    this.state.renaming_conversation_id = None;
                                    this.sidebar_list_focus.focus(window, cx);
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element()
            } else {
                let row_focus = keyed_focus_handle(
                    sidebar_focus_id("focus-sidebar-thread", conv_id.as_uuid()),
                    window,
                    cx,
                );
                let menu_focus = keyed_focus_handle(
                    sidebar_focus_id("focus-sidebar-thread-menu", conv_id.as_uuid()),
                    window,
                    cx,
                );
                let view_select = view.clone();
                let view_menu = view.clone();
                div()
                    .id(SharedString::from(format!("sidebar-thread-{row_idx}")))
                    .role(AccessRole::ListItem)
                    .aria_selected(is_active)
                    // Arrow keys move a highlight while focus stays on the list, so the
                    // highlighted row is reported as the focused one. A row must not claim this
                    // while it holds focus itself, or while an overlay row can claim it too.
                    .when(is_kbd_focused && root_list_focused, |this| {
                        this.aria_active_descendant()
                    })
                    .group(row_group.clone())
                    .test_support()
                    .aria_label(match mark {
                        Some(mark) => SharedString::from(format!("{title}, {}", mark.label())),
                        None => title.clone(),
                    })
                    .track_focus(&row_focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .relative()
                    .cursor_pointer()
                    .h(row_h)
                    .mx(px(6.))
                    .px(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if is_kbd_focused {
                        p.primary
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(is_kbd_focused, |this| {
                        this.shadow(focus_ring_inset_shadow(p))
                    })
                    .shale_focus_ring(p)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
                    .when(is_active, |this| {
                        this.bg(p.elevated)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!is_active && is_kbd_focused, |this| {
                        this.bg(p.sidebar_hover).text_color(p.foreground)
                    })
                    .when(!is_active && !is_kbd_focused, |this| {
                        this.text_color(if *is_today {
                            p.foreground
                        } else {
                            p.muted_foreground
                        })
                        .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                    })
                    .on_click(move |_, window, cx| {
                        view_select.update(cx, |this, cx| {
                            this.state.mode = AppMode::Chat;
                            this.state
                                .focus_sidebar_row(SidebarFocusTarget::Conversation(conv_id));
                            this.focus_composer(window, cx);
                            this.discard_dictation_when_leaving_chat(Some(conv_id));
                            this.state.pending_create_request_id = None;
                            this.emit_navigation(AppCommand::SelectConversation {
                                conversation_id: conv_id,
                            });
                            if this.state.active_tree.as_ref().map(|t| t.conversation().id)
                                != Some(conv_id)
                            {
                                this.state.highlighted_message_id = None;
                            }
                            cx.notify();
                        });
                    })
                    .when(is_active, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(active_bar_top)
                                .w(px(3.))
                                .h(active_bar_h)
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "sidebar-thread-title-{row_idx}"
                            )))
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(metrics.title_font_px))
                            .child(title),
                    )
                    .child(
                        h_flex()
                            .gap(px(3.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-thread-menu-{row_idx}"
                                    )))
                                    .role(AccessRole::Button)
                                    .aria_expanded(is_menu_open)
                                    .test_support()
                                    .aria_label(actions_label.clone())
                                    .track_focus(&menu_focus)
                                    .tab_index(0)
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .w(px(metrics.thread_menu_button_px))
                                    .h(px(metrics.thread_menu_button_px))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .opacity(if is_menu_open { 1.0 } else { 0.0 })
                                    .group_hover(row_group, |s| s.opacity(1.0))
                                    .hover(|s| s.bg(p.elevated))
                                    .focus_visible(|s| {
                                        s.opacity(1.0).border_1().border_color(p.primary)
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        view_menu.update(cx, |this, cx| {
                                            this.state.active_thread_menu_id = if this
                                                .state
                                                .active_thread_menu_id
                                                == Some(conv_id)
                                            {
                                                None
                                            } else {
                                                Some(conv_id)
                                            };
                                            cx.notify();
                                        });
                                    })
                                    .child(
                                        Icon::new(IconName::Ellipsis)
                                            .xsmall()
                                            .text_color(p.muted_foreground),
                                    ),
                            )
                            .child(if let Some(mark) = mark {
                                mark.render(("sidebar-activity", row_idx), mark.label(), p)
                            } else {
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-thread-time-{row_idx}"
                                    )))
                                    .test_support()
                                    .text_size(px(metrics.meta_font_px))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono)
                                    .font_features(tabular_mono_features())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child(rel)
                                    .into_any_element()
                            }),
                    )
                    .into_any_element()
            };

            let mut wrapper = v_flex().w_full().child(row_main);

            if is_menu_open && !is_renaming {
                let mut action_tray = v_flex()
                    .id("sidebar-thread-action-tray")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(actions_label)
                    .when_some(tray_focus.as_ref(), |this, focus| this.track_focus(focus))
                    .mx(px(8.))
                    .my(px(3.))
                    .p(px(6.))
                    .gap(px(5.))
                    .rounded(px(6.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shale_focus_ring(p);

                let can_fork = is_active && active_leaf.is_some();
                let view_pin = view.clone();
                let view_rename = view.clone();
                let view_delete = view.clone();
                let mut primary_row = h_flex()
                    .gap(px(4.))
                    .flex_wrap()
                    .items_center()
                    .child(
                        Button::new("thread-action-pin")
                            .ghost()
                            .xsmall()
                            .icon(if is_pinned {
                                IconName::StarFill
                            } else {
                                IconName::Star
                            })
                            .label(l.t(if is_pinned {
                                "sidebar-unpin"
                            } else {
                                "sidebar-pin"
                            }))
                            .on_click(move |_, window, cx| {
                                view_pin.update(cx, |this, cx| {
                                    let next_pinned = !is_pinned;
                                    if let Some(c) = this
                                        .state
                                        .conversations
                                        .iter_mut()
                                        .find(|c| c.id == conv_id)
                                    {
                                        c.pinned = next_pinned;
                                    }
                                    if let Some(t) = &mut this.state.active_tree
                                        && t.conversation().id == conv_id
                                    {
                                        t.conversation_mut().pinned = next_pinned;
                                    }
                                    this.close_sidebar_tray(window, cx);
                                    this.state.bump_sidebar_generation();
                                    this.emit_command(AppCommand::PinConversation {
                                        conversation_id: conv_id,
                                        pinned: next_pinned,
                                    });
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("thread-action-rename")
                            .ghost()
                            .xsmall()
                            .label(l.t("rename"))
                            .on_click(move |_, window, cx| {
                                view_rename.update(cx, |this, cx| {
                                    this.begin_sidebar_rename(
                                        SidebarFocusTarget::Conversation(conv_id),
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    );

                if can_fork && let Some(leaf_id) = active_leaf {
                    let view_fork = view.clone();
                    primary_row = primary_row.child(
                        Button::new("thread-action-fork")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ExternalLink)
                            .label(l.t("sidebar-fork"))
                            .on_click(move |_, window, cx| {
                                view_fork.update(cx, |this, cx| {
                                    this.close_sidebar_tray(window, cx);
                                    this.emit_command(AppCommand::ForkConversation {
                                        conversation_id: conv_id,
                                        pivot_message_id: leaf_id,
                                        new_title: None,
                                    });
                                    cx.notify();
                                });
                            }),
                    );
                }

                let view_new_window = view.clone();
                primary_row = primary_row.child(
                    Button::new("thread-action-new-window")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ExternalLink)
                        .label(l.t("sidebar-open-window"))
                        .accessibility_label(l.t("sidebar-open-window"))
                        .on_click(move |_, window, cx| {
                            view_new_window.update(cx, |this, cx| {
                                this.close_sidebar_tray(window, cx);
                                this.open_new_window(Some(conv_id), cx);
                                cx.notify();
                            });
                        }),
                );

                let delete_title = menu_title.as_deref().unwrap_or_default();
                primary_row = primary_row.child(
                    Button::new("thread-action-delete")
                        .ghost()
                        .danger()
                        .xsmall()
                        .icon(IconName::Delete)
                        .label(l.t("sidebar-delete-chat"))
                        .accessibility_label(
                            l.t_with("sidebar-delete-chat-name", &[("name", delete_title.into())]),
                        )
                        .tooltip(
                            l.t_with("sidebar-delete-chat-tip", &[("name", delete_title.into())]),
                        )
                        .on_click(move |_, window, cx| {
                            view_delete.update(cx, |this, cx| {
                                this.request_delete_conversation(conv_id, window, cx);
                            });
                        }),
                );

                action_tray = action_tray.child(primary_row);

                if !folders_snapshot.is_empty() || current_folder.is_some() {
                    let mut folder_row = h_flex().gap(px(4.)).flex_wrap().items_center();
                    for (f_idx, (fid, fname)) in folders_snapshot.iter().enumerate() {
                        let fid = *fid;
                        let is_current = current_folder == Some(fid);
                        let view_move = view.clone();
                        folder_row = folder_row.child(
                            Button::new(SharedString::from(format!(
                                "thread-action-move-folder-{f_idx}"
                            )))
                            .outline()
                            .xsmall()
                            .icon(IconName::Folder)
                            .label(fname.clone())
                            .on_click(move |_, window, cx| {
                                view_move.update(cx, |this, cx| {
                                    let target = if is_current { None } else { Some(fid) };
                                    if let Some(c) = this
                                        .state
                                        .conversations
                                        .iter_mut()
                                        .find(|c| c.id == conv_id)
                                    {
                                        c.folder_id = target;
                                    }
                                    if let Some(t) = &mut this.state.active_tree
                                        && t.conversation().id == conv_id
                                    {
                                        t.conversation_mut().folder_id = target;
                                    }
                                    this.close_sidebar_tray(window, cx);
                                    this.state.bump_sidebar_generation();
                                    this.emit_command(AppCommand::MoveConversationToFolder {
                                        conversation_id: conv_id,
                                        folder_id: target,
                                    });
                                    cx.notify();
                                });
                            }),
                        );
                    }
                    if let Some(current_folder_id) = current_folder {
                        let view_unfile = view.clone();
                        let unfile_name = folders_snapshot
                            .iter()
                            .find(|(id, _)| *id == current_folder_id)
                            .map_or_else(
                                || l.t("sidebar-unfile"),
                                |(_, fname)| {
                                    l.t_with(
                                        "sidebar-unfile-name",
                                        &[("name", fname.as_str().into())],
                                    )
                                },
                            );
                        folder_row = folder_row.child(
                            Button::new("thread-action-unfile")
                                .ghost()
                                .xsmall()
                                .label(l.t("sidebar-unfile"))
                                .accessibility_label(unfile_name.clone())
                                .tooltip(unfile_name)
                                .on_click(move |_, window, cx| {
                                    view_unfile.update(cx, |this, cx| {
                                        if let Some(c) = this
                                            .state
                                            .conversations
                                            .iter_mut()
                                            .find(|c| c.id == conv_id)
                                        {
                                            c.folder_id = None;
                                        }
                                        if let Some(t) = &mut this.state.active_tree
                                            && t.conversation().id == conv_id
                                        {
                                            t.conversation_mut().folder_id = None;
                                        }
                                        this.close_sidebar_tray(window, cx);
                                        this.state.bump_sidebar_generation();
                                        this.emit_command(AppCommand::MoveConversationToFolder {
                                            conversation_id: conv_id,
                                            folder_id: None,
                                        });
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    action_tray = action_tray.child(folder_row);
                }

                wrapper = wrapper.child(action_tray);
            }

            if *in_folder {
                div().pl(px(10.)).child(wrapper).into_any_element()
            } else {
                wrapper.into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SidebarMetrics;

    #[test]
    fn sidebar_metrics_baseline_100_percent_matches_design_tokens() {
        let normal = SidebarMetrics::new(false, 1.0);
        assert!((normal.scale - 1.0).abs() < 1e-6);
        assert_eq!(normal.scale_milli(), 1000);
        assert!((normal.title_font_px - 13.0).abs() < 1e-6);
        assert!((normal.folder_font_px - 12.5).abs() < 1e-6);
        assert!((normal.meta_font_px - 11.0).abs() < 1e-6);
        assert_eq!(normal.row_height_px, 30.0);
        assert_eq!(normal.folder_height_px, 28.0);
        assert_eq!(normal.section_pt_px, 14.0);
        assert_eq!(normal.section_pb_px, 4.0);
        assert_eq!(normal.active_bar_height_px, 18.0);
        assert_eq!(normal.active_bar_top_px, 6.0);
        assert_eq!(normal.footer_min_height_px, 60.0);

        let compact = SidebarMetrics::new(true, 1.0);
        assert_eq!(compact.row_height_px, 24.0);
        assert_eq!(compact.folder_height_px, 24.0);
        assert_eq!(compact.section_pt_px, 10.0);
        assert_eq!(compact.active_bar_height_px, 16.0);
        assert_eq!(compact.active_bar_top_px, 4.0);
    }

    #[test]
    fn sidebar_metrics_scale_monotonically_from_85_to_140_with_vertical_clearance() {
        let scales = [0.85_f32, 1.0, 1.15, 1.20, 1.30, 1.40];
        for compact in [false, true] {
            let mut prev: Option<SidebarMetrics> = None;
            for scale in scales {
                let m = SidebarMetrics::new(compact, scale);
                assert!((m.scale - scale).abs() < 1e-6);
                assert!(
                    m.row_height_px >= m.title_font_px * 1.75,
                    "row height {} must leave comfortable vertical clearance for {}px title (compact={compact}, scale={scale})",
                    m.row_height_px,
                    m.title_font_px
                );
                assert!(
                    m.folder_height_px >= m.folder_font_px * 1.75,
                    "folder height {} must leave comfortable vertical clearance for {}px name (compact={compact}, scale={scale})",
                    m.folder_height_px,
                    m.folder_font_px
                );
                assert!(
                    m.active_bar_top_px + m.active_bar_height_px <= m.row_height_px,
                    "active indicator bar must stay inside row bounds"
                );
                assert!(
                    m.thread_menu_button_px <= m.row_height_px,
                    "thread menu hit target must stay inside row bounds"
                );
                assert!(
                    m.folder_action_button_px <= m.folder_height_px,
                    "folder action hit targets must stay inside folder row bounds"
                );

                if let Some(p) = prev {
                    assert!(m.title_font_px > p.title_font_px);
                    assert!(m.folder_font_px > p.folder_font_px);
                    assert!(m.meta_font_px > p.meta_font_px);
                    assert!(m.row_height_px > p.row_height_px);
                    assert!(m.folder_height_px > p.folder_height_px);
                    assert!(m.footer_min_height_px > p.footer_min_height_px);
                    assert!(m.scale_milli() > p.scale_milli());
                }
                prev = Some(m);
            }
        }

        let m140 = SidebarMetrics::new(false, 1.40);
        assert!((m140.title_font_px - 18.2).abs() < 1e-4);
        assert!((m140.folder_font_px - 17.5).abs() < 1e-4);
        assert!((m140.meta_font_px - 15.4).abs() < 1e-4);
        assert_eq!(m140.row_height_px, 42.0);
        assert_eq!(m140.folder_height_px, 40.0);
        assert_eq!(m140.footer_min_height_px, 84.0);
    }

    #[test]
    fn sidebar_metrics_clamp_non_finite_and_out_of_range_scales() {
        let low = SidebarMetrics::new(false, 0.25);
        assert!((low.scale - 0.85).abs() < 1e-6);

        let high = SidebarMetrics::new(false, 3.0);
        assert!((high.scale - 1.40).abs() < 1e-6);

        let nan = SidebarMetrics::new(false, f32::NAN);
        assert!((nan.scale - 1.0).abs() < 1e-6);

        let inf = SidebarMetrics::new(false, f32::INFINITY);
        assert!((inf.scale - 1.0).abs() < 1e-6);
    }
}
