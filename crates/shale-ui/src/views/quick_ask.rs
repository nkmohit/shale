//! Spotlight-style Quick Ask floating card (both in-window overlay and standalone window).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Styled as _, Window, div, prelude::*, px,
};

use crate::theme::{
    ShalePalette, kbd_chip, platform_shortcut, popover_shadow, provider_dot, shale_strata_mark,
    tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::thread::{build_blockquote_style, build_markdown_style, code_block_copy_actions};

impl ShaleRootView {
    pub(crate) fn render_quick_ask_card(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let qa = &self.state.quick_ask;
        let has_response = !qa.response.trim().is_empty();
        let is_local = qa.provider.is_local();
        let model_id = qa.model_id.clone();
        let provider = qa.provider;
        let response_text = qa.response.clone();
        let error_text = qa.error.clone();
        let is_streaming = qa.is_streaming;
        let show_answer_pane = has_response || is_streaming || error_text.is_some();
        let is_focused = self
            .quick_ask_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let latency_label = qa
            .latency
            .map(|l| format!("{}ms · {:.0} tok/s", l.ttft_ms, l.tokens_per_sec));

        v_flex()
            .id("shale-quick-ask-card")
            .test_support()
            .aria_label("Quick Ask")
            .w_full()
            .max_w(px(680.))
            .mx(px(16.))
            .rounded(px(12.))
            .bg(p.popover)
            .border_1()
            .border_color(if is_focused { p.primary } else { p.border })
            .shadow(popover_shadow(p))
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                // Large Spotlight input row (56px)
                h_flex()
                    .h(px(56.))
                    .px(px(18.))
                    .gap(px(12.))
                    .items_center()
                    .child(shale_strata_mark(18., p.primary, p.muted_foreground))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.quick_ask_input)
                                .id("quick-ask-input")
                                .appearance(false)
                                .large()
                                .aria_label("Ask Shale"),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(24.))
                            .px(px(8.))
                            .gap(px(6.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .border_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .child(provider_dot(provider, cx))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .whitespace_nowrap()
                                    .child(model_id),
                            ),
                    )
                    .child(kbd_chip("Esc", cx)),
            )
            .when(show_answer_pane, |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .max_h(px(420.))
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .overflow_hidden()
                        .child(
                            v_flex()
                                .id("quick-ask-answer-scroll")
                                .w_full()
                                .max_h(px(420.))
                                .px(px(18.))
                                .py(px(14.))
                                .gap(px(8.))
                                .overflow_y_scrollbar()
                                .when(is_streaming || latency_label.is_some(), |el| {
                                    el.child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if is_streaming {
                                                        p.primary
                                                    } else {
                                                        p.tertiary
                                                    })
                                                    .whitespace_nowrap()
                                                    .child(if is_streaming {
                                                        "ANSWER · Streaming…"
                                                    } else {
                                                        "ANSWER"
                                                    }),
                                            )
                                            .when_some(latency_label, |row, lat| {
                                                row.child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .font_family(mono.clone())
                                                        .font_features(tabular_mono_features())
                                                        .text_color(p.tertiary)
                                                        .whitespace_nowrap()
                                                        .child(lat),
                                                )
                                            }),
                                    )
                                })
                                .when_some(error_text, |el, err| {
                                    el.child(
                                        h_flex()
                                            .id("quick-ask-error")
                                            .test_support()
                                            .gap(px(8.))
                                            .px(px(10.))
                                            .py(px(8.))
                                            .rounded(px(8.))
                                            .bg(p.danger.opacity(0.12))
                                            .border_1()
                                            .border_color(p.danger.opacity(0.4))
                                            .items_center()
                                            .child(
                                                Icon::new(IconName::TriangleAlert)
                                                    .small()
                                                    .text_color(p.danger),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(px(12.5))
                                                    .text_color(p.danger)
                                                    .child(err),
                                            ),
                                    )
                                })
                                .when(has_response, |el| {
                                    el.child(
                                        TextView::markdown("quick-ask-md", response_text)
                                            .style(build_markdown_style(p))
                                            .blockquote_style(build_blockquote_style(p))
                                            .selectable(true)
                                            .stream_fade(is_streaming)
                                            .code_block_actions(code_block_copy_actions),
                                    )
                                })
                                .when(is_streaming && !has_response, |el| {
                                    el.child(
                                        div()
                                            .id("quick-ask-streaming-placeholder")
                                            .test_support()
                                            .text_size(px(13.))
                                            .text_color(p.muted_foreground)
                                            .child("Thinking…"),
                                    )
                                }),
                        ),
                )
            })
            .child(
                // Footer strip (36px)
                h_flex()
                    .h(px(36.))
                    .px(px(14.))
                    .bg(p.surface)
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .min_w_0()
                            .overflow_hidden()
                            .child(if is_streaming {
                                Button::new("quick-ask-stop")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Square)
                                    .label("Stop")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_quick_ask(cx);
                                    }))
                                    .into_any_element()
                            } else {
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.muted_foreground)
                                            .whitespace_nowrap()
                                            .child("Ask"),
                                    )
                                    .into_any_element()
                            })
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.muted_foreground)
                                            .whitespace_nowrap()
                                            .child("Dismiss"),
                                    ),
                            )
                            .child(
                                Button::new("quick-ask-promote")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ExternalLink)
                                    .label("Open in full chat")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.promote_quick_ask(window, cx);
                                    })),
                            )
                            .child(kbd_chip(platform_shortcut("⌘↵", "Ctrl+↵"), cx))
                            .child(
                                Button::new("quick-ask-arena")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::LayoutDashboard)
                                    .label("Open in Arena")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_quick_ask_in_arena(window, cx);
                                    })),
                            )
                            .child(kbd_chip(platform_shortcut("⌘⇧A", "Ctrl+Shift+A"), cx)),
                    )
                    .child(if is_local {
                        h_flex()
                            .gap(px(5.))
                            .items_center()
                            .flex_shrink_0()
                            .child(Icon::new(IconName::Cpu).xsmall().text_color(p.success))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono)
                                    .text_color(p.muted_foreground)
                                    .whitespace_nowrap()
                                    .child(format!("Local · {}", provider.display_name())),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono)
                            .text_color(p.tertiary)
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .child(provider.display_name())
                            .into_any_element()
                    }),
            )
    }

    pub(crate) fn render_quick_ask_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);

        div()
            .id("shale-quick-ask-overlay")
            .test_support()
            .aria_label("Quick Ask overlay")
            .size_full()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(110.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.dismiss_quick_ask(window, cx);
                }),
            )
            .child(self.render_quick_ask_card(window, cx))
    }
}
