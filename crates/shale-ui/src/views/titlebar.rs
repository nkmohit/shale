//! Top 34px hairline title bar with the Shale brand, navigation toggles, 4-mode switcher, model pill, and perf chip.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, TitleBar, h_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};

use crate::state::AppMode;
use crate::theme::{ShalePalette, provider_dot, shale_strata_mark, tabular_mono_features};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_titlebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let vw: f32 = window.viewport_size().width.into();
        let compact_bar = vw < 1100.0;
        let ultra_compact = vw < 980.0;

        let active_mode = self.state.mode;
        let title = self.state.active_conversation_title().to_owned();
        let model_label = self.state.active_model_short_name();
        let provider = self.state.active_provider;
        let sidebar_collapsed = self.state.sidebar_collapsed;
        let inspector_collapsed = self.effective_inspector_collapsed(window);
        let show_perf = self.state.show_perf_chip && !ultra_compact;
        let perf = self.state.perf;
        let is_dark = self.state.is_dark;

        let mode_btn = |mode: AppMode, id: &'static str, cx: &mut Context<Self>| {
            let selected = active_mode == mode;
            div()
                .id(id)
                .test_support()
                .aria_label(mode.label())
                .cursor_pointer()
                .h(px(22.))
                .min_w(px(if compact_bar { 56. } else { 72. }))
                .px(px(if compact_bar { 8. } else { 10. }))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(px(12.))
                .when(selected, |this| {
                    this.bg(p.background)
                        .border_1()
                        .border_color(p.input_border)
                        .text_color(p.foreground)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!selected, |this| {
                    this.text_color(p.muted_foreground)
                        .hover(|s| s.text_color(p.foreground))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_mode(mode, window, cx);
                }))
                .child(mode.label())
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
                    .accessibility_label("Toggle sidebar")
                    .tooltip("Toggle sidebar")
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
            .aria_label("Workspace mode switcher")
            .h(px(26.))
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border_subtle)
            .items_center()
            .flex_shrink_0()
            .child(mode_btn(AppMode::Chat, "mode-chat", cx))
            .child(mode_btn(AppMode::Arena, "mode-arena", cx));

        let right_cluster = h_flex()
            .gap(px(6.))
            .items_center()
            .flex_shrink_0()
            .child(
                div()
                    .id("titlebar-model-pill")
                    .test_support()
                    .aria_label(format!("Active model: {model_label}"))
                    .cursor_pointer()
                    .h(px(24.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(p.elevated)
                    .border_1()
                    .border_color(p.border)
                    .hover(|s| s.border_color(p.input_border))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.cycle_model();
                        this.persist_preferences();
                        cx.notify();
                    }))
                    .child(provider_dot(provider, cx))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.foreground)
                            .max_w(px(if compact_bar { 108. } else { 156. }))
                            .truncate()
                            .child(model_label),
                    )
                    .child(
                        gpui_kit::component::Icon::new(IconName::ChevronDown)
                            .xsmall()
                            .text_color(p.muted_foreground),
                    ),
            )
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
                    .accessibility_label("Open Quick Ask")
                    .tooltip(format!(
                        "Quick Ask ({})",
                        crate::theme::platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space")
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let next = if this.state.mode == AppMode::QuickAsk {
                            AppMode::Chat
                        } else {
                            AppMode::QuickAsk
                        };
                        this.set_mode(next, window, cx);
                    })),
            )
            .when(!ultra_compact, |this| {
                this.child(
                    Button::new("toggle-shortcuts")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Info)
                        .accessibility_label("Keyboard shortcuts")
                        .tooltip("Keyboard shortcuts")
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
                    .accessibility_label("Toggle color theme")
                    .tooltip("Toggle Dark / Light theme")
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
                    .accessibility_label("Toggle inspector")
                    .tooltip("Toggle inspector")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_inspector(window, cx);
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
