//! Settings workspace view with left sub-nav, General preferences, Providers + presets, MCP, 6-theme Appearance, and Usage & Cost.

mod appearance;
mod cost;
mod data;
mod data_cards;
mod general;
#[cfg(test)]
mod import_summary_tests;
mod keybindings;
mod language;
mod mcp;
mod mcp_permissions;
mod ollama;
mod presets;
mod prompts;
mod providers;
mod sync_card;
mod theme_tiles;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::ScrollBounce;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Pixels, SharedString, Styled as _, Window, div, prelude::*, px,
};

use crate::i18n::Translate as _;
use crate::state::SettingsTab;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, UiFontScale, scaled_ui_px};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _, Orientation};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

use super::root_keyboard::{arrow_key_step, wrapping_step};

/// Icon shown for a Settings section in the navigation and the Command Palette.
pub(crate) const fn settings_tab_icon(tab: SettingsTab) -> IconName {
    match tab {
        SettingsTab::General => IconName::Settings2,
        SettingsTab::Providers => IconName::Globe,
        SettingsTab::Mcp => IconName::SquareTerminal,
        SettingsTab::Appearance => IconName::Palette,
        SettingsTab::Presets => IconName::Bot,
        SettingsTab::Prompts => IconName::File,
        SettingsTab::Keybindings => IconName::Menu,
        SettingsTab::UsageCost => IconName::LayoutDashboard,
        SettingsTab::Data => IconName::Inbox,
    }
}

/// Returns the width of the Settings navigation column at `100%` zoom.
fn settings_nav_width(_compact_nav: bool) -> f32 {
    196.0
}

impl ShaleRootView {
    fn select_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        let changed = self.state.settings_tab != tab;
        if changed {
            self.state.recording_global_shortcut = false;
            self.state.recording_in_app_action = None;
            self.state.in_app_shortcut_conflict = None;
        }
        self.state.settings_tab = tab;
        if changed && tab == SettingsTab::Keybindings {
            self.state.announce_visible_global_shortcut_conflict();
        }
        cx.notify();
    }

    pub(crate) fn render_settings(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        let active_tab = self.state.settings_tab;
        let vw: f32 = window.viewport_size().width.into();
        let compact_nav = vw < 1100.0;
        let ui = UiFontScale::from_app(cx);

        let mut nav = v_flex()
            .id("settings-nav")
            .test_support()
            .role(AccessRole::TabList)
            .aria_label("Settings sections")
            .aria_orientation(Orientation::Vertical)
            .w(ui.px(settings_nav_width(compact_nav)))
            .h_full()
            .flex_shrink_0()
            .bg(p.surface)
            .border_r_1()
            .border_color(p.border)
            .p(px(10.))
            .gap(px(2.))
            .child(
                div()
                    .px(px(10.))
                    .pt(px(6.))
                    .pb(px(10.))
                    .text_size(ui.px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(l.t("settings-nav-heading")),
            );

        let nav_focus: Vec<FocusHandle> = SettingsTab::ALL
            .iter()
            .map(|tab| {
                keyed_focus_handle(
                    SharedString::from(format!("focus-settings-nav-{}", tab.nav_id_suffix())),
                    window,
                    cx,
                )
            })
            .collect();
        for (tab_idx, &tab) in SettingsTab::ALL.iter().enumerate() {
            let selected = tab == active_tab;
            let sibling_focus = nav_focus.clone();
            nav = nav.child(
                div()
                    .id(SharedString::from(format!(
                        "settings-nav-{}",
                        tab.nav_id_suffix()
                    )))
                    .role(AccessRole::Tab)
                    .aria_selected(selected)
                    .test_support()
                    .aria_label(l.t(tab.message_key()))
                    .track_focus(&nav_focus[tab_idx])
                    .tab_index(0)
                    .tab_stop(true)
                    .relative()
                    .cursor_pointer()
                    .h(ui.px(30.))
                    .px(px(9.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .shale_focus_ring(p)
                    .when(selected, |this| {
                        this.bg(p.elevated)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!selected, |this| {
                        this.text_color(p.muted_foreground)
                            .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_settings_tab(tab, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        let Some(step) = arrow_key_step(event) else {
                            return;
                        };
                        let next = wrapping_step(tab_idx, step, SettingsTab::ALL.len());
                        this.select_settings_tab(SettingsTab::ALL[next], cx);
                        sibling_focus[next].focus(window, cx);
                        cx.stop_propagation();
                    }))
                    .when(selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(ui.px(6.))
                                .w(px(3.))
                                .h(ui.px(18.))
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(
                        Icon::new(settings_tab_icon(tab))
                            .xsmall()
                            .text_color(if selected {
                                p.primary
                            } else {
                                p.muted_foreground
                            }),
                    )
                    .child(
                        div()
                            .text_size(ui.px(13.))
                            .whitespace_nowrap()
                            .truncate()
                            .child(l.t(tab.message_key())),
                    ),
            );
        }

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Providers => self
                .render_settings_providers(window, cx)
                .into_any_element(),
            SettingsTab::Mcp => self.render_settings_mcp(window, cx).into_any_element(),
            SettingsTab::Appearance => self
                .render_settings_appearance(window, cx)
                .into_any_element(),
            SettingsTab::Presets => self.render_settings_presets(window, cx).into_any_element(),
            SettingsTab::Prompts => self.render_settings_prompts(window, cx).into_any_element(),
            SettingsTab::Keybindings => self
                .render_settings_keybindings(window, cx)
                .into_any_element(),
            SettingsTab::UsageCost => self
                .render_settings_usage_cost(window, cx)
                .into_any_element(),
            SettingsTab::Data => self.render_settings_data(window, cx).into_any_element(),
        };

        div()
            .id("shale-settings-view")
            .role(AccessRole::Region)
            .test_support()
            .aria_label(l.t("settings-label"))
            .flex()
            .flex_row()
            .items_stretch()
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .child(nav)
            .child(
                div()
                    .id("settings-content-pane")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(l.t("settings-content"))
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .relative()
                    .overflow_hidden()
                    // Built by hand rather than with `overflow_y_scrollbar`, which owns its scroll
                    // handle: the provider deep link needs one it can move.
                    .child(ScrollBounce::new(
                        "settings-content-bounce",
                        &self.settings_scroll_handle,
                        div()
                            .id("settings-content-scroll")
                            .size_full()
                            .min_w_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.settings_scroll_handle)
                            .px(px(if compact_nav { 20. } else { 32. }))
                            .py(px(24.))
                            .child(div().w_full().min_w_0().max_w(px(880.)).child(body)),
                    ))
                    .vertical_scrollbar(&self.settings_scroll_handle),
            )
    }

    fn settings_content_width(&self, window: &Window) -> f32 {
        let vw: f32 = window.viewport_size().width.into();
        let sidebar_w = if self.state.sidebar_collapsed {
            crate::motion::SIDEBAR_COLLAPSED_WIDTH
        } else {
            crate::motion::SIDEBAR_EXPANDED_WIDTH
        };
        let compact_nav = vw < 1100.0;
        let nav_w: f32 =
            scaled_ui_px(settings_nav_width(compact_nav), self.state.ui_font_scale).into();
        let pad_w = if compact_nav { 40.0 } else { 64.0 };
        (vw - sidebar_w - nav_w - pad_w).clamp(240.0, 880.0)
    }
}

/// Sentence about where secrets are kept, with a warning icon while they are
/// kept for this session only. The text keeps its normal color, because the
/// warning color is too faint for small text in light themes.
fn secret_storage_text(
    id: &'static str,
    text: &'static str,
    size: Pixels,
    color: Hsla,
    session_only: bool,
    p: ShalePalette,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .min_w_0()
        .gap(px(6.))
        .items_start()
        .when(session_only, |this| {
            this.child(
                Icon::new(IconName::TriangleAlert)
                    .xsmall()
                    .mt(px(2.))
                    .flex_shrink_0()
                    .text_color(p.warning),
            )
        })
        .child(
            div()
                .id(id)
                .test_support()
                .a11y_static_text(text)
                .flex_1()
                .min_w_0()
                .text_size(size)
                .text_color(color)
                .child(text),
        )
}

/// Button inside a masked field that shows or hides its value.
///
/// Replaces `Input::mask_toggle()`, whose 10.5px button leaves the rest of the field, which is a
/// target of its own, right next to the icon.
fn secret_visibility_toggle(input: &gpui_kit::Entity<InputState>, cx: &gpui_kit::App) -> Button {
    let masked = input.read(cx).presentation().is_masked();
    let input = input.clone();
    Button::new("toggle-secret-visibility")
        .ghost()
        .xsmall()
        .min_w(MIN_POINTER_TARGET)
        .min_h(MIN_POINTER_TARGET)
        .tab_stop(false)
        .icon(if masked {
            IconName::Eye
        } else {
            IconName::EyeOff
        })
        .accessibility_label(if masked { "Show secret" } else { "Hide secret" })
        .on_click(move |_, window, cx| {
            input.update(cx, |input, cx| input.toggle_masked(window, cx));
        })
}

fn settings_page_heading(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    p: ShalePalette,
) -> impl IntoElement {
    v_flex()
        .min_w_0()
        .max_w_full()
        .gap(px(4.))
        .child(
            div()
                .min_w_0()
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(title.into()),
        )
        .child(
            div()
                .min_w_0()
                .text_size(px(12.5))
                .text_color(p.muted_foreground)
                .child(subtitle.into()),
        )
}

fn settings_labeled_field(
    label_id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    p: ShalePalette,
    control: impl IntoElement,
) -> gpui_kit::Div {
    let label = label.into();
    v_flex()
        .min_w_0()
        .gap(px(4.))
        .child(
            div()
                .id(label_id.into())
                .test_support()
                .a11y_static_text(label.clone())
                .w_full()
                .min_w_0()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.muted_foreground)
                .child(label),
        )
        .child(div().w_full().min_w_0().child(control))
}

fn settings_field_hint(
    hint_id: impl Into<SharedString>,
    hint: impl Into<SharedString>,
    p: ShalePalette,
) -> impl IntoElement {
    let hint = hint.into();
    div()
        .id(hint_id.into())
        .test_support()
        .a11y_static_text(hint.clone())
        .w_full()
        .min_w_0()
        .text_size(px(11.))
        .text_color(p.tertiary)
        .child(hint)
}

/// Renders an empty-state panel matching the Settings -> MCP card layout.
///
/// Set `nested` when placing the panel inside another `p.surface` card.
fn settings_empty_state(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    body: &'static str,
    nested: bool,
    p: ShalePalette,
) -> impl ParentElement + IntoElement {
    let (bg, border, radius, pad) = if nested {
        (p.muted, p.border_subtle, px(6.), px(16.))
    } else {
        (p.surface, p.border, px(8.), px(20.))
    };
    v_flex()
        .id(id)
        .role(AccessRole::Group)
        .test_support()
        .aria_label(title)
        .w_full()
        .min_w_0()
        .p(pad)
        .gap(px(12.))
        .rounded(radius)
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap(px(10.))
                .items_center()
                .child(
                    div()
                        .w(px(32.))
                        .h(px(32.))
                        .flex_shrink_0()
                        .rounded(px(8.))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(icon).size(px(16.)).text_color(p.primary)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child(title),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .child(body),
                        ),
                ),
        )
}
