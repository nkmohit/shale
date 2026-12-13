//! Top 34px hairline title bar with navigation toggles, 4-mode switcher, model pill, and perf chip.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, TitleBar, h_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _, Window, div,
    prelude::*, px,
};

use crate::state::AppMode;
use crate::theme::{ShalePalette, provider_dot};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_titlebar(
        &self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let active_mode = self.state.mode;
        let title = self.state.active_conversation_title().to_owned();
        let model_label = self.state.active_model_short_name();
        let provider = self.state.active_provider;
        let sidebar_collapsed = self.state.sidebar_collapsed;
        let inspector_collapsed = self.state.inspector_collapsed;
        let show_perf = self.state.show_perf_chip;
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
                .min_w(px(72.))
                .px(px(10.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .when(selected, |this| {
                    this.bg(p.background)
                        .border_1()
                        .border_color(p.input_border)
                        .text_color(p.foreground)
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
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
            .gap(px(8.))
            .items_center()
            .min_w_0()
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
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("titlebar-conv-title")
                    .max_w(px(260.))
                    .truncate()
                    .text_size(px(13.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .child(title),
            );

        let center_switcher = h_flex()
            .id("mode-switcher")
            .h(px(26.))
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border_subtle)
            .items_center()
            .child(mode_btn(AppMode::Chat, "mode-chat", cx))
            .child(mode_btn(AppMode::Arena, "mode-arena", cx))
            .child(mode_btn(AppMode::QuickAsk, "mode-quick-ask", cx))
            .child(mode_btn(AppMode::Settings, "mode-settings", cx));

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
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.cycle_model();
                        cx.notify();
                    }))
                    .child(provider_dot(provider, cx))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_family(mono.clone())
                            .text_color(p.foreground)
                            .max_w(px(160.))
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
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.background.opacity(0.45))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(11.))
                        .font_family(mono.clone())
                        .text_color(p.muted_foreground)
                        .child(format!("{:.0} MB", perf.rss_mb))
                        .child(div().text_color(p.border).child("·"))
                        .child(format!("{:.0} fps", perf.fps)),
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
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.inspector_collapsed = !this.state.inspector_collapsed;
                        cx.notify();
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
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(left_cluster)
                    .child(center_switcher)
                    .child(right_cluster),
            )
    }
}
