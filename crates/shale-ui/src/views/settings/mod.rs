//! Settings workspace view with left sub-nav, General preferences, Providers + presets,
//! MCP servers, Appearance, Usage & Cost, Assistant Presets, Prompts, Keybindings, and Data.

mod appearance;
mod cost;
mod data;
mod general;
mod keybindings;
mod mcp;
mod presets;
mod prompts;
mod providers;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};

use shale_core::{ShaleThemeTokens, ThemeAppearance};

use crate::state::SettingsTab;
use crate::theme::{ShalePalette, core_rgba_to_hsla};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_settings(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let active_tab = self.state.settings_tab;
        let vw: f32 = window.viewport_size().width.into();
        let compact_nav = vw < 1100.0;

        let mut nav = v_flex()
            .w(px(if compact_nav { 164. } else { 196. }))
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
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child("SETTINGS"),
            );

        for &tab in SettingsTab::ALL {
            let selected = tab == active_tab;
            let icon = match tab {
                SettingsTab::General => IconName::Settings2,
                SettingsTab::Providers => IconName::Globe,
                SettingsTab::Mcp => IconName::SquareTerminal,
                SettingsTab::Appearance => IconName::Palette,
                SettingsTab::Presets => IconName::Bot,
                SettingsTab::Prompts => IconName::File,
                SettingsTab::Keybindings => IconName::Menu,
                SettingsTab::UsageCost => IconName::LayoutDashboard,
                SettingsTab::Data => IconName::Inbox,
            };
            nav = nav.child(
                div()
                    .id(SharedString::from(format!("settings-nav-{}", tab.label())))
                    .test_support()
                    .aria_label(tab.label())
                    .relative()
                    .cursor_pointer()
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(px(6.))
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
                        if this.state.settings_tab != tab {
                            this.state.recording_global_shortcut = false;
                        }
                        this.state.settings_tab = tab;
                        cx.notify();
                    }))
                    .when(selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(6.))
                                .w(px(3.))
                                .h(px(18.))
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(Icon::new(icon).xsmall().text_color(if selected {
                        p.primary
                    } else {
                        p.muted_foreground
                    }))
                    .child(
                        div()
                            .text_size(px(13.))
                            .whitespace_nowrap()
                            .truncate()
                            .child(tab.label()),
                    ),
            );
        }

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Providers => self
                .render_settings_providers(window, cx)
                .into_any_element(),
            SettingsTab::Mcp => self.render_settings_mcp(cx).into_any_element(),
            SettingsTab::Appearance => self
                .render_settings_appearance(window, cx)
                .into_any_element(),
            SettingsTab::Presets => self.render_settings_presets(cx).into_any_element(),
            SettingsTab::Prompts => self.render_settings_prompts(cx).into_any_element(),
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
            .test_support()
            .aria_label("Settings workspace")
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
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .id("settings-content-scroll")
                            .size_full()
                            .overflow_y_scrollbar()
                            .px(px(if compact_nav { 20. } else { 32. }))
                            .py(px(24.))
                            .child(div().w_full().max_w(px(880.)).child(body)),
                    ),
            )
    }
}

pub(super) fn settings_page_heading(
    title: &'static str,
    subtitle: &'static str,
    p: ShalePalette,
) -> impl IntoElement {
    v_flex()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(p.muted_foreground)
                .child(subtitle),
        )
}

pub(super) fn theme_tile_id(name: &str) -> &'static str {
    match name {
        "Shale Dark" => "theme-tile-dark",
        "Shale Light" => "theme-tile-light",
        "Catppuccin Mocha" => "theme-tile-catppuccin-mocha",
        "Gruvbox Dark" => "theme-tile-gruvbox-dark",
        "Tokyo Night" => "theme-tile-tokyo-night",
        "Rosé Pine Dawn" => "theme-tile-rose-pine-dawn",
        _ => "theme-tile-custom",
    }
}

pub(super) fn theme_preview_tile(
    id: &'static str,
    tokens: &ShaleThemeTokens,
    selected: bool,
    p: ShalePalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let bg = core_rgba_to_hsla(tokens.background);
    let sidebar = core_rgba_to_hsla(tokens.surface);
    let elevated = core_rgba_to_hsla(tokens.elevated_surface);
    let accent = core_rgba_to_hsla(tokens.accent);
    let fg = core_rgba_to_hsla(tokens.text);
    let syn_kw = core_rgba_to_hsla(tokens.syntax.keyword);
    let syn_str = core_rgba_to_hsla(tokens.syntax.string);
    let appearance_badge = match tokens.appearance {
        ThemeAppearance::Dark => "Dark",
        ThemeAppearance::Light => "Light",
    };

    div()
        .id(id)
        .cursor_pointer()
        .flex_1()
        .min_w(px(180.))
        .rounded(px(8.))
        .border_2()
        .border_color(if selected { p.primary } else { p.border })
        .bg(p.surface)
        .overflow_hidden()
        .child(
            // Live mini-window preview (sidebar + message prose + syntax code strip + accent button)
            h_flex()
                .h(px(90.))
                .w_full()
                .bg(bg)
                .child(
                    v_flex()
                        .w(px(54.))
                        .h_full()
                        .bg(sidebar)
                        .p(px(8.))
                        .gap(px(5.))
                        .child(div().w(px(28.)).h(px(4.)).rounded_full().bg(accent))
                        .child(
                            div()
                                .w(px(34.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(fg.opacity(0.32)),
                        )
                        .child(
                            div()
                                .w(px(26.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(fg.opacity(0.20)),
                        )
                        .child(
                            div()
                                .mt(px(8.))
                                .w(px(30.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(accent.opacity(0.55)),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .p(px(10.))
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(84.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(fg.opacity(0.65)),
                        )
                        .child(
                            div()
                                .w(px(112.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(fg.opacity(0.28)),
                        )
                        .child(
                            // Mini syntax code preview pill
                            h_flex()
                                .h(px(14.))
                                .px(px(5.))
                                .gap(px(4.))
                                .rounded(px(4.))
                                .bg(elevated)
                                .items_center()
                                .child(div().w(px(18.)).h(px(3.)).rounded_full().bg(syn_kw))
                                .child(div().w(px(28.)).h(px(3.)).rounded_full().bg(syn_str))
                                .child(
                                    div()
                                        .w(px(16.))
                                        .h(px(3.))
                                        .rounded_full()
                                        .bg(fg.opacity(0.35)),
                                ),
                        )
                        .child(
                            h_flex()
                                .mt(px(4.))
                                .gap(px(5.))
                                .items_center()
                                .child(div().w(px(36.)).h(px(10.)).rounded(px(3.)).bg(accent))
                                .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(syn_kw))
                                .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(syn_str)),
                        ),
                ),
        )
        .child(
            h_flex()
                .h(px(34.))
                .px(px(10.))
                .border_t_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .min_w_0()
                        .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(accent))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .truncate()
                                .child(tokens.name.clone()),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(5.))
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.elevated)
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(appearance_badge),
                        )
                        .when(selected, |this| {
                            this.child(
                                Icon::new(IconName::CircleCheck)
                                    .xsmall()
                                    .text_color(p.primary),
                            )
                        }),
                ),
        )
}
