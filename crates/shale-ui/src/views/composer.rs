//! Sticky detached floating chat composer with auto-growing textarea, attachments, and toolbar.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, box_shadow, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px, rgba,
};

use crate::state::AppMode;
use crate::theme::{ShalePalette, format_bytes, format_number, platform_shortcut, provider_dot};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_composer(
        &self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let text_value = self.composer_input.read(cx).value();
        let has_text = !text_value.trim().is_empty();
        let tok_est = self.state.composer_token_estimate(&text_value);
        let is_streaming = self.state.is_streaming();
        let model_label = self.state.active_model_short_name();
        let provider = self.state.active_provider;
        let preset_name = self
            .state
            .active_preset()
            .map(|pr| pr.name.clone())
            .unwrap_or_else(|| "General".into());
        let preset_slot = self
            .state
            .active_preset()
            .and_then(|pr| pr.hotkey_slot)
            .map(|s| {
                if cfg!(target_os = "macos") {
                    format!("⌘{s}")
                } else {
                    format!("Ctrl+{s}")
                }
            });
        let mcp_count = self.state.connected_mcp_tool_count();
        let mcp_enabled = self.state.mcp_enabled_in_composer;
        let attachments = self.state.composer_attachments.clone();
        let editing_id = self.state.editing_message_id;

        let mut card = v_flex()
            .id("shale-composer-card")
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .rounded(px(10.))
            .bg(p.popover)
            .border_1()
            .border_color(if editing_id.is_some() {
                p.primary.opacity(0.65)
            } else {
                p.input_border
            })
            .when(!p.is_dark, |this| {
                this.shadow(vec![
                    box_shadow(0., 1., 2., 0., rgba(0x00_00_00_0D).into()),
                    box_shadow(0., 8., 24., 0., rgba(0x00_00_00_0F).into()),
                ])
            });

        if editing_id.is_some() {
            card = card.child(
                h_flex()
                    .px(px(12.))
                    .py(px(6.))
                    .bg(p.primary.opacity(0.10))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(Icon::new(IconName::Undo2).xsmall().text_color(p.primary))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.primary)
                                    .child("Editing message on a new branch"),
                            ),
                    )
                    .child(
                        Button::new("cancel-edit-branch")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.state.editing_message_id = None;
                                this.composer_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                cx.notify();
                            })),
                    ),
            );
        }

        if !attachments.is_empty() {
            let mut chip_row = h_flex().px(px(12.)).pt(px(10.)).gap(px(6.)).flex_wrap();
            for (idx, att) in attachments.into_iter().enumerate() {
                let att_id = att.id;
                let size_str = format_bytes(att.size_bytes);
                let name = att.name;
                let remove_label = format!("Remove {name}");
                chip_row = chip_row.child(
                    h_flex()
                        .id(SharedString::from(format!("composer-att-{idx}")))
                        .test_support()
                        .aria_label(name.clone())
                        .h(px(24.))
                        .px(px(8.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.border_subtle)
                        .items_center()
                        .child(
                            Icon::new(IconName::FileText)
                                .xsmall()
                                .text_color(p.muted_foreground),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.foreground)
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .child(size_str),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("remove-att-{idx}")))
                                .test_support()
                                .aria_label(remove_label)
                                .cursor_pointer()
                                .text_color(p.muted_foreground)
                                .hover(|s| s.text_color(p.foreground))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.composer_attachments.retain(|a| a.id != att_id);
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                );
            }
            card = card.child(chip_row);
        }

        card = card
            .child(
                div().px(px(12.)).pt(px(10.)).pb(px(4.)).child(
                    Textarea::new(&self.composer_input)
                        .appearance(false)
                        .aria_label("Message composer"),
                ),
            )
            .child(
                h_flex()
                    .h(px(38.))
                    .px(px(8.))
                    .pb(px(4.))
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        // Left controls: model picker, preset pill, MCP toggle
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(
                                div()
                                    .id("composer-model-picker")
                                    .cursor_pointer()
                                    .h(px(26.))
                                    .px(px(8.))
                                    .rounded(px(6.))
                                    .bg(p.elevated.opacity(0.75))
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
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
                                            .text_size(px(12.))
                                            .font_family(mono.clone())
                                            .text_color(p.foreground)
                                            .max_w(px(150.))
                                            .truncate()
                                            .child(model_label),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .text_color(p.muted_foreground),
                                    ),
                            )
                            .child(
                                div()
                                    .id("composer-preset-pill")
                                    .cursor_pointer()
                                    .h(px(26.))
                                    .px(px(8.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(p.border)
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_command_palette(window, cx);
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(preset_name),
                                    )
                                    .when_some(preset_slot, |this, slot| {
                                        this.child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_family(mono.clone())
                                                .text_color(p.tertiary)
                                                .child(slot),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .id("composer-mcp-toggle")
                                    .cursor_pointer()
                                    .h(px(26.))
                                    .px(px(8.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(if mcp_enabled {
                                        p.primary.opacity(0.35)
                                    } else {
                                        p.border_subtle
                                    })
                                    .when(mcp_enabled, |this| this.bg(p.primary.opacity(0.10)))
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.mcp_enabled_in_composer =
                                            !this.state.mcp_enabled_in_composer;
                                        cx.notify();
                                    }))
                                    .child(Icon::new(IconName::Cpu).xsmall().text_color(
                                        if mcp_enabled {
                                            p.primary
                                        } else {
                                            p.muted_foreground
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if mcp_enabled {
                                                p.primary
                                            } else {
                                                p.muted_foreground
                                            })
                                            .child("MCP"),
                                    )
                                    .child(
                                        div()
                                            .h(px(16.))
                                            .min_w(px(18.))
                                            .px(px(5.))
                                            .rounded_full()
                                            .bg(if mcp_enabled {
                                                p.primary.opacity(0.20)
                                            } else {
                                                p.elevated
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(10.))
                                            .font_family(mono.clone())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if mcp_enabled {
                                                p.primary
                                            } else {
                                                p.muted_foreground
                                            })
                                            .child(format!("{mcp_count}")),
                                    ),
                            ),
                    )
                    .child(
                        // Right controls: Arena launch, token estimate, Send/Stop button
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new("composer-arena-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::LayoutDashboard)
                                    .label("Arena")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_mode(AppMode::Arena, window, cx);
                                    })),
                            )
                            .when(tok_est > 0, |this| {
                                let label = format!("~{} tok", format_number(tok_est as u64));
                                this.child(
                                    div()
                                        .id("composer-token-estimate")
                                        .test_support()
                                        .aria_label(label.clone())
                                        .text_size(px(11.))
                                        .font_family(mono.clone())
                                        .text_color(p.tertiary)
                                        .child(label),
                                )
                            })
                            .child(if is_streaming {
                                div()
                                    .id("composer-stop-btn")
                                    .test_support()
                                    .aria_label("Stop generation")
                                    .cursor_pointer()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(px(6.))
                                    .bg(p.foreground)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_generation(cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::Square)
                                            .xsmall()
                                            .text_color(p.background),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .id("composer-send-btn")
                                    .test_support()
                                    .aria_label("Send message")
                                    .cursor_pointer()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(px(6.))
                                    .bg(if has_text { p.primary } else { p.elevated })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_composer(window, cx);
                                    }))
                                    .child(Icon::new(IconName::ArrowUp).xsmall().text_color(
                                        if has_text {
                                            p.primary_foreground
                                        } else {
                                            p.tertiary
                                        },
                                    ))
                                    .into_any_element()
                            }),
                    ),
            );

        v_flex()
            .w_full()
            .px(px(24.))
            .pt(px(4.))
            .pb(px(12.))
            .gap(px(5.))
            .flex_shrink_0()
            .bg(p.background)
            .child(card)
            .child(
                div()
                    .w_full()
                    .text_center()
                    .text_size(px(11.))
                    .text_color(p.tertiary)
                    .child(format!(
                        "↵ send  ·  ⇧↵ newline  ·  {} stop  ·  {} commands",
                        platform_shortcut("⌘.", "Ctrl+."),
                        platform_shortcut("⌘K", "Ctrl+K"),
                    )),
            )
    }
}
