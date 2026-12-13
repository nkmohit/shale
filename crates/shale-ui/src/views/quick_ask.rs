//! Spotlight-style Quick Ask floating card (both in-window overlay and standalone window).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, box_shadow, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px, rgba,
};
use shale_core::AppCommand;

use crate::state::AppMode;
use crate::theme::{ShalePalette, kbd_chip, platform_shortcut, provider_dot, shale_strata_mark};
use crate::views::ShaleRootView;
use crate::views::thread::{build_markdown_style, code_block_copy_actions};

impl ShaleRootView {
    pub(crate) fn render_quick_ask_card(
        &self,
        _window: &mut Window,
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
        let is_streaming = qa.is_streaming;
        let latency_label = qa
            .latency
            .map(|l| format!("{}ms · {:.0} tok/s", l.ttft_ms, l.tokens_per_sec));

        let card_shadow = if p.is_dark {
            vec![box_shadow(0., 24., 64., 0., rgba(0x00_00_00_78).into())]
        } else {
            vec![box_shadow(0., 24., 64., 0., rgba(0x00_00_00_22).into())]
        };

        v_flex()
            .id("shale-quick-ask-card")
            .test_support()
            .aria_label("Quick Ask")
            .w(px(680.))
            .rounded(px(12.))
            .bg(p.popover)
            .border_1()
            .border_color(p.border)
            .shadow(card_shadow)
            .overflow_hidden()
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
                            .child(provider_dot(provider, cx))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_family(mono.clone())
                                    .text_color(p.foreground)
                                    .child(model_id),
                            ),
                    )
                    .child(kbd_chip("Esc", cx)),
            )
            .when(has_response, |this| {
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
                                .when_some(latency_label, |el, lat| {
                                    el.child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.tertiary)
                                                    .child("ANSWER"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_family(mono.clone())
                                                    .text_color(p.tertiary)
                                                    .child(lat),
                                            ),
                                    )
                                })
                                .child(
                                    TextView::markdown("quick-ask-md", response_text)
                                        .style(build_markdown_style(p))
                                        .selectable(true)
                                        .stream_fade(is_streaming)
                                        .code_block_actions(code_block_copy_actions),
                                ),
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
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .items_center()
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.muted_foreground)
                                            .child("Dismiss"),
                                    ),
                            )
                            .child(
                                Button::new("quick-ask-promote")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ExternalLink)
                                    .label("Promote to chat")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let qa = this.state.quick_ask.clone();
                                        let prompt = {
                                            let typed =
                                                this.quick_ask_input.read(cx).value().to_string();
                                            if typed.trim().is_empty() {
                                                qa.prompt
                                            } else {
                                                typed
                                            }
                                        };
                                        this.emit_command(AppCommand::PromoteQuickAsk {
                                            prompt,
                                            response: qa.response,
                                            provider: qa.provider,
                                            model_id: qa.model_id,
                                        });
                                        this.set_mode(AppMode::Chat, window, cx);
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
                                        this.set_mode(AppMode::Arena, window, cx);
                                    })),
                            )
                            .child(kbd_chip(platform_shortcut("⌘⇧A", "Ctrl+Shift+A"), cx)),
                    )
                    .child(if is_local {
                        h_flex()
                            .gap(px(5.))
                            .items_center()
                            .child(Icon::new(IconName::Cpu).xsmall().text_color(p.success))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_family(mono)
                                    .text_color(p.muted_foreground)
                                    .child(format!("Local · {}", provider.display_name())),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .text_size(px(11.))
                            .font_family(mono)
                            .text_color(p.tertiary)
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
        let backdrop: gpui_kit::Hsla = if p.is_dark {
            rgba(0x00_00_00_8C).into()
        } else {
            rgba(0x0F_10_13_40).into()
        };

        div()
            .id("shale-quick-ask-overlay")
            .test_support()
            .aria_label("Quick Ask overlay")
            .size_full()
            .bg(backdrop)
            .flex()
            .justify_center()
            .items_start()
            .pt(px(110.))
            .child(self.render_quick_ask_card(window, cx))
    }
}
