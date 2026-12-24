//! The tiles that show a theme before it is chosen.

use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    FontWeight, InteractiveElement as _, ParentElement as _, Styled as _, div, prelude::*, px,
};
use shale_core::{ShaleThemeTokens, ThemeAppearance, UiLocale};

use crate::i18n::Translate as _;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, core_rgba_to_hsla};

pub(super) fn theme_tile_id(name: &str) -> &'static str {
    match name {
        "Shale Dark" => "theme-tile-dark",
        "Shale Light" => "theme-tile-light",
        "Shale High-Contrast Dark" => "theme-tile-high-contrast-dark",
        "Shale High-Contrast Light" => "theme-tile-high-contrast-light",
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
    l: UiLocale,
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
        ThemeAppearance::Dark => l.t("appearance-dark"),
        ThemeAppearance::Light => l.t("appearance-light"),
    };

    div()
        .id(id)
        .cursor_pointer()
        .tab_index(0)
        .shale_focus_ring_shadow_only(p)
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
