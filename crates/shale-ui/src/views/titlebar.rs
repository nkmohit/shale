//! Top 34px hairline title bar with the Shale brand, navigation toggles, 2-mode Chat/Arena switcher, and compact utility actions.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, TitleBar, h_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};

use crate::i18n::Translate as _;
use crate::state::AppMode;
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, platform_shortcut, shale_strata_mark,
    tabular_mono_features,
};
use crate::views::{ShaleRootView, keyed_focus_handle};

/// Viewport width below which the title bar switches to compact button widths.
const COMPACT_TITLEBAR_WIDTH: f32 = 1100.0;
/// Viewport width below which secondary title bar items (perf chip, shortcuts icon) hide.
const ULTRA_COMPACT_TITLEBAR_WIDTH: f32 = 980.0;

impl ShaleRootView {
    pub(crate) fn render_titlebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.ui_locale();
        let mono = cx.theme().mono_font_family.clone();
        let vw: f32 = window.viewport_size().width.into();
        let compact_bar = vw < COMPACT_TITLEBAR_WIDTH;
        let ultra_compact = vw < ULTRA_COMPACT_TITLEBAR_WIDTH;

        let active_mode = self.state.mode;
        let title = match &self.state.active_tree {
            Some(_) => self.state.active_conversation_title().to_owned().into(),
            None => l.t("new-chat"),
        };
        let sidebar_collapsed = self.state.sidebar_collapsed;
        let inspector_collapsed = self.effective_inspector_collapsed(window);
        let show_perf = self.state.show_perf_chip && !ultra_compact;
        let perf = self.state.perf;
        let is_dark = self.state.is_dark;

        let mode_btn =
            |mode: AppMode, id: &'static str, window: &mut Window, cx: &mut Context<Self>| {
                let selected = active_mode == mode;
                let btn_focus = keyed_focus_handle(
                    gpui_kit::SharedString::from(format!("focus-titlebar-{id}")),
                    window,
                    cx,
                );
                div()
                    .id(id)
                    .test_support()
                    .aria_label(l.t(mode.message_key()))
                    .track_focus(&btn_focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .h(px(22.))
                    .min_w(px(if compact_bar { 56. } else { 72. }))
                    .px(px(if compact_bar { 8. } else { 10. }))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(if selected {
                        p.input_border
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .when(selected, |this| {
                        this.bg(p.background)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!selected, |this| {
                        this.text_color(p.muted_foreground)
                            .hover(|s| s.text_color(p.foreground))
                    })
                    .shale_focus_ring(p)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_mode(mode, window, cx);
                    }))
                    .child(l.t(mode.message_key()))
            };

        let left_cluster = h_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap(px(8.))
            .items_center()
            .child(
                Button::new("toggle-sidebar")
                    .ghost()
                    .xsmall()
                    .icon(if sidebar_collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeft
                    })
                    .accessibility_label(l.t("titlebar-toggle-sidebar"))
                    .tooltip(l.t("titlebar-toggle-sidebar"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.sidebar_collapsed = !this.state.sidebar_collapsed;
                        this.persist_preferences();
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .id("titlebar-brand")
                    .test_support()
                    .aria_label("Shale")
                    .gap(px(8.))
                    .items_center()
                    .flex_shrink_0()
                    .child(shale_strata_mark(14., p.primary, p.muted_foreground))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child("Shale"),
                    ),
            )
            .child(
                div()
                    .id("titlebar-conv-title")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.muted_foreground)
                    .child(title),
            );

        let center_switcher = h_flex()
            .id("mode-switcher")
            .test_support()
            .aria_label(l.t("titlebar-mode-switcher"))
            .h(px(26.))
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border_subtle)
            .items_center()
            .flex_shrink_0()
            .child(mode_btn(AppMode::Chat, "mode-chat", window, cx))
            .child(mode_btn(AppMode::Arena, "mode-arena", window, cx));

        let right_cluster = h_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .justify_end()
            .gap(px(6.))
            .items_center()
            .when(show_perf, |this| {
                this.child(
                    div()
                        .id("titlebar-perf-chip")
                        .test_support()
                        .aria_label(perf.summary_label())
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.background.opacity(0.45))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.muted_foreground)
                        .child(perf.rss_label())
                        .child(div().text_color(p.border).child("·"))
                        .child(perf.fps_label()),
                )
            })
            .child(
                Button::new("titlebar-quick-ask")
                    .ghost()
                    .xsmall()
                    .icon(IconName::SquareTerminal)
                    .accessibility_label(l.t("titlebar-open-quick-ask"))
                    .tooltip(l.t_with(
                        "name-with-hint",
                        &[
                            ("name", l.t("titlebar-quick-ask").as_ref().into()),
                            (
                                "hint",
                                platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space").into(),
                            ),
                        ],
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_quick_ask(window, cx);
                    })),
            )
            .when(!ultra_compact, |this| {
                this.child(
                    Button::new("toggle-shortcuts")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Info)
                        .accessibility_label(l.t("titlebar-shortcuts"))
                        .tooltip(l.t("titlebar-shortcuts"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_keyboard_cheatsheet(window, cx);
                        })),
                )
            })
            .child(
                Button::new("toggle-theme")
                    .ghost()
                    .xsmall()
                    .icon(if is_dark {
                        IconName::Sun
                    } else {
                        IconName::Moon
                    })
                    .accessibility_label(l.t("titlebar-toggle-theme"))
                    .tooltip(l.t_with(
                        "name-with-hint",
                        &[
                            ("name", l.t("titlebar-toggle-theme-tip").as_ref().into()),
                            ("hint", platform_shortcut("⌘⇧T", "Ctrl+Shift+T").into()),
                        ],
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next_dark = !this.state.is_dark;
                        this.set_theme_dark(next_dark, cx);
                    })),
            )
            .child(
                Button::new("toggle-inspector")
                    .ghost()
                    .xsmall()
                    .icon(if inspector_collapsed {
                        IconName::PanelRightOpen
                    } else {
                        IconName::PanelRight
                    })
                    .accessibility_label(l.t("titlebar-toggle-inspector"))
                    .tooltip(l.t("titlebar-toggle-inspector"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_inspector(window, cx);
                    })),
            )
            .child(
                Button::new("titlebar-settings")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Settings)
                    .accessibility_label(l.t("titlebar-open-settings"))
                    .tooltip(l.t_with(
                        "name-with-hint",
                        &[
                            ("name", l.t("mode-settings").as_ref().into()),
                            ("hint", platform_shortcut("⌘,", "Ctrl+,").into()),
                        ],
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let next = if this.state.mode == AppMode::Settings {
                            AppMode::Chat
                        } else {
                            AppMode::Settings
                        };
                        this.set_mode(next, window, cx);
                    })),
            );

        TitleBar::new()
            .window_controls(false)
            .bg(p.surface)
            .border_color(p.border)
            .px(px(10.))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(if compact_bar { 8. } else { 12. }))
                    .child(left_cluster)
                    .child(center_switcher)
                    .child(right_cluster),
            )
    }
}
