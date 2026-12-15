//! Virtualized flat chat thread using `MessageScroller`, streaming Markdown, sparkline, citations, and MCP cards.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextViewStyle;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    App, ClipboardItem, Context, Entity, FontWeight, HighlightStyle, Hsla, InteractiveElement as _,
    IntoElement, Overflow, ParentElement as _, PathBuilder, Pixels, SharedString, StyleRefinement,
    Styled as _, StyledText, Window, canvas, div, point, prelude::*, px,
};
use shale_core::{
    AppCommand, ConversationId, MessageId, MessageStatus, ProviderKind, Role, ToolApprovalState,
    ToolCallRecord, estimate_cost_for_model,
};

use crate::state::{estimate_tokens, strip_markdown_plain, word_count};
use crate::theme::{
    ShalePalette, format_number, format_usd, kbd_chip, platform_shortcut, popover_shadow,
    provider_dot_color, provider_short_badge, tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::approval_args;

impl ShaleRootView {
    pub(crate) fn render_thread(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if self.state.active_message_count() == 0 {
            return self.render_empty_state(window, cx).into_any_element();
        }

        let p = ShalePalette::from_app(cx);
        let view = cx.entity();
        let row_style = StyleRefinement::default().px(px(0.)).pb(px(0.));
        let list_style = StyleRefinement::default().pt(px(12.)).pb(px(12.));

        let scroller = MessageScroller::new(
            "shale-message-scroller",
            self.scroller.clone(),
            move |ix, window, cx| render_message_row(&view, ix, window, cx),
        )
        .scrollbar(true)
        .jump_button(true)
        .with_jump_button_label("Jump to latest")
        .with_bottom_fade(p.background)
        .with_row_style(row_style)
        .with_list_style(list_style);

        v_flex()
            .id("shale-thread-pane")
            .test_support()
            .aria_label("Chat thread")
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroller)
                    .when(self.state.in_chat_find_open, |this| {
                        this.child(self.render_in_chat_find_bar(window, cx))
                    }),
            )
            .child(self.render_composer(window, cx))
            .into_any_element()
    }

    fn render_in_chat_find_bar(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let total = self.state.in_chat_find_matches.len();
        let has_query = !self.state.in_chat_find_query.trim().is_empty();
        let counter_label = if total > 0 {
            let current = self.state.in_chat_find_current.min(total - 1) + 1;
            format!("{current} / {total}")
        } else if has_query {
            "0 / 0".into()
        } else {
            String::new()
        };

        h_flex()
            .id("shale-in-chat-find")
            .test_support()
            .aria_label("In-chat find bar")
            .absolute()
            .top(px(12.))
            .right(px(20.))
            .h(px(36.))
            .px(px(10.))
            .gap(px(6.))
            .rounded(px(8.))
            .bg(p.popover)
            .border_1()
            .border_color(p.border)
            .shadow(popover_shadow(p))
            .items_center()
            .child(
                Icon::new(IconName::Search)
                    .xsmall()
                    .text_color(p.muted_foreground),
            )
            .child(
                div().w(px(188.)).child(
                    Input::new(&self.in_chat_find_input)
                        .id("in-chat-find-input")
                        .appearance(false)
                        .small()
                        .aria_label("Find in conversation"),
                ),
            )
            .when(!counter_label.is_empty(), |this| {
                this.child(
                    div()
                        .id("in-chat-find-counter")
                        .test_support()
                        .aria_label(counter_label.clone())
                        .px(px(4.))
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono)
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .text_color(if total > 0 {
                            p.muted_foreground
                        } else {
                            p.danger
                        })
                        .child(counter_label),
                )
            })
            .child(
                Button::new("in-chat-find-prev")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronUp)
                    .disabled(total == 0)
                    .accessibility_label("Previous match")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.in_chat_find_prev(cx);
                        this.in_chat_find_input
                            .update(cx, |input, cx| input.focus(window, cx));
                    })),
            )
            .child(
                Button::new("in-chat-find-next")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronDown)
                    .disabled(total == 0)
                    .accessibility_label("Next match")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.in_chat_find_next(cx);
                        this.in_chat_find_input
                            .update(cx, |input, cx| input.focus(window, cx));
                    })),
            )
            .child(
                Button::new("in-chat-find-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .accessibility_label("Close find bar")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_in_chat_find(window, cx);
                    })),
            )
    }
}

fn render_message_row(
    view: &Entity<ShaleRootView>,
    ix: usize,
    _window: &mut Window,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();

    let row_data = {
        let root = view.read(cx);
        let Some(tree) = root.state.active_tree.as_ref() else {
            return div().into_any_element();
        };
        let path = tree.current_active_path();
        let Some(msg) = path.get(ix).copied() else {
            return div().into_any_element();
        };
        let conv_id = tree.conversation().id;
        let (sib_idx, sib_total, _) = tree.siblings(msg.id);
        let is_first_branched = path
            .iter()
            .position(|m| tree.siblings(m.id).1 > 1)
            .is_some_and(|first_ix| first_ix == ix);
        let first_pending_call_id = path.iter().find_map(|m| {
            m.tool_calls
                .iter()
                .find(|tc| tc.approval == ToolApprovalState::Pending)
                .map(|tc| tc.id)
        });
        let reasoning_open = root.state.expanded_reasoning.contains(&msg.id);
        let sources_open = root.state.expanded_sources.contains(&msg.id);
        let citations = root
            .state
            .message_citations
            .get(&msg.id)
            .cloned()
            .unwrap_or_default();
        let copied = root.state.copied_message_id == Some(msg.id);
        let copied_plain = root.state.copied_plain_message_id == Some(msg.id);
        let highlighted = root.state.highlighted_message_id == Some(msg.id);
        let compact = root.state.compact_density;
        let show_timestamps = root.state.show_timestamps;
        let sparkline_samples = if matches!(
            msg.status,
            MessageStatus::Pending | MessageStatus::Streaming
        ) {
            root.state.token_rate_samples.clone()
        } else {
            Vec::new()
        };
        let expanded_outputs = root.state.expanded_tool_outputs.clone();
        let always_allow = root.state.always_allow_tools.clone();
        let is_last = ix + 1 == path.len();
        (
            conv_id,
            msg.clone(),
            sib_idx,
            sib_total,
            is_first_branched,
            first_pending_call_id,
            reasoning_open,
            sources_open,
            citations,
            copied,
            copied_plain,
            highlighted,
            compact,
            show_timestamps,
            sparkline_samples,
            expanded_outputs,
            always_allow,
            is_last,
        )
    };

    let (
        conv_id,
        msg,
        sib_idx,
        sib_total,
        is_first_branched,
        first_pending_call_id,
        reasoning_open,
        sources_open,
        citations,
        copied,
        copied_plain,
        highlighted,
        compact,
        show_timestamps,
        sparkline_samples,
        expanded_outputs,
        always_allow,
        is_last,
    ) = row_data;

    let msg_id = msg.id;
    let is_user = msg.role == Role::User;
    let is_assistant = msg.role == Role::Assistant;
    let is_streaming = matches!(
        msg.status,
        MessageStatus::Pending | MessageStatus::Streaming
    );
    let timestamp = msg.created_at.format("%H:%M").to_string();
    let row_group: SharedString = format!("msg-row-grp-{ix}").into();

    // Header bar
    let role_glyph = if is_user {
        div()
            .w(px(18.))
            .h(px(18.))
            .rounded(px(4.))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(
                Icon::new(IconName::CircleUser)
                    .xsmall()
                    .text_color(p.muted_foreground),
            )
    } else {
        let kind = msg.provider_id.unwrap_or(ProviderKind::Anthropic);
        let dot = provider_dot_color(kind, p.is_dark);
        div()
            .w(px(18.))
            .h(px(18.))
            .rounded(px(4.))
            .bg(dot.opacity(0.18))
            .border_1()
            .border_color(dot.opacity(0.45))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .text_size(px(11.))
            .font_family(mono.clone())
            .font_weight(FontWeight::BOLD)
            .text_color(dot)
            .child(provider_short_badge(kind))
    };

    let role_name: String = match msg.role {
        Role::User => "You".into(),
        Role::Assistant => msg
            .model_id
            .as_deref()
            .map(friendly_model_name)
            .unwrap_or_else(|| "Assistant".into()),
        Role::System => "System".into(),
        Role::Tool => "Tool".into(),
    };

    let provider_tag = msg.provider_id.map(|kind| {
        Tag::custom(p.elevated, p.muted_foreground, p.border)
            .outline()
            .small()
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .whitespace_nowrap()
                    .child(kind.display_name().to_lowercase()),
            )
    });

    // Assistant telemetry strip (tabular mono >= 11px Medium)
    let mut telemetry = h_flex().gap(px(6.)).items_center().flex_shrink_0();
    if is_assistant && is_streaming {
        let current_tps = sparkline_samples
            .last()
            .copied()
            .or_else(|| msg.latency.map(|l| l.tokens_per_sec as f32))
            .unwrap_or(64.0);
        telemetry = telemetry
            .child(
                h_flex()
                    .h(px(20.))
                    .px(px(6.))
                    .gap(px(6.))
                    .rounded(px(5.))
                    .bg(p.primary.opacity(0.10))
                    .border_1()
                    .border_color(p.primary.opacity(0.28))
                    .items_center()
                    .flex_shrink_0()
                    .child(render_sparkline(sparkline_samples, p.primary))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.primary)
                            .whitespace_nowrap()
                            .child(format!("{current_tps:.0} tok/s")),
                    ),
            )
            .when(show_timestamps, |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child(timestamp.clone()),
                )
            });
    } else if is_assistant {
        let mut parts: Vec<String> = Vec::new();
        if let Some(lat) = msg.latency {
            parts.push(format!("{}ms", lat.ttft_ms));
            parts.push(format!("{:.0} tok/s", lat.tokens_per_sec));
        }
        if let Some(usage) = msg.usage {
            parts.push(format!("{} tok", format_number(usage.total_tokens())));
            if let (Some(prov), Some(model_id)) = (msg.provider_id, msg.model_id.as_deref())
                && let Some(cost) = estimate_cost_for_model(prov, model_id, &usage)
            {
                parts.push(format_usd(cost));
            }
        }
        if !parts.is_empty() {
            telemetry = telemetry.child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(parts.join(" · ")),
            );
        }
        if show_timestamps {
            telemetry = telemetry.child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(timestamp),
            );
        }
    } else {
        if is_user {
            let copy_text = msg.content.clone();
            let view_copy = view.clone();
            let view_edit = view.clone();
            let content_for_edit = msg.content.clone();
            telemetry = telemetry.child(
                h_flex()
                    .id(SharedString::from(format!("user-header-actions-{ix}")))
                    .gap(px(2.))
                    .items_center()
                    .opacity(0.0)
                    .group_hover(row_group.clone(), |s| s.opacity(1.0))
                    .child(
                        Button::new(("msg-copy", ix))
                            .ghost()
                            .xsmall()
                            .icon(if copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .label(if copied { "Copied" } else { "Copy" })
                            .tooltip("Copy message")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                    copy_text.clone(),
                                ));
                                view_copy.update(cx, |this, cx| {
                                    this.state.copied_message_id = Some(msg_id);
                                    this.state.copied_plain_message_id = None;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new(("msg-edit-branch", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Undo2)
                            .label("Edit")
                            .tooltip("Edit & branch")
                            .on_click(move |_, window, cx| {
                                view_edit.update(cx, |this, cx| {
                                    this.state.editing_message_id = Some(msg_id);
                                    this.composer_input.update(cx, |s, cx| {
                                        s.set_value(content_for_edit.clone(), window, cx);
                                        s.focus(window, cx);
                                    });
                                    cx.notify();
                                });
                            }),
                    ),
            );
        }
        if show_timestamps {
            telemetry = telemetry.child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(timestamp),
            );
        }
    }

    let header = h_flex()
        .h(px(22.))
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .min_w_0()
        .child(
            h_flex()
                .gap(px(8.))
                .items_center()
                .min_w_0()
                .child(role_glyph)
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .truncate()
                        .child(role_name),
                )
                .when_some(provider_tag, |this, tag| this.child(tag)),
        )
        .child(telemetry);

    // Optional collapsible reasoning disclosure
    let reasoning_block = msg.reasoning.as_ref().map(|reasoning| {
        let view_toggle = view.clone();
        let reasoning_text = reasoning.clone();
        let tok_hint = msg
            .usage
            .map(|u| u.reasoning_tokens)
            .filter(|&t| t > 0)
            .map(|t| format!("Thought · {t} tok"))
            .unwrap_or_else(|| "Thought process".into());

        v_flex()
            .w_full()
            .gap(px(6.))
            .child(
                div()
                    .id(("reasoning-toggle", ix))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.muted_foreground)
                    .hover(|s| s.text_color(p.foreground))
                    .on_click(move |_, _, cx| {
                        view_toggle.update(cx, |this, cx| {
                            if !this.state.expanded_reasoning.remove(&msg_id) {
                                this.state.expanded_reasoning.insert(msg_id);
                            }
                            this.scroller.update(cx, |s, cx| {
                                s.remeasure_items(ix..ix + 1, cx);
                            });
                            cx.notify();
                        });
                    })
                    .child(
                        Icon::new(if reasoning_open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall(),
                    )
                    .child(tok_hint),
            )
            .when(reasoning_open, |this| {
                this.child(
                    div()
                        .pl(px(12.))
                        .border_l_2()
                        .border_color(p.border)
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .text_color(p.muted_foreground)
                        .child(reasoning_text),
                )
            })
    });

    // Body content: Markdown + native LaTeX Math display cards + native Mermaid vector diagrams
    let body_el = crate::views::rich_blocks::render_rich_message_body(
        msg_id,
        ix,
        &msg.content,
        is_assistant,
        is_streaming,
        p,
        cx,
    );

    // Clickable `[1]` citation pills + collapsible `Sources (N)` drawer
    let sources_block = (!citations.is_empty()).then(|| {
        let count = citations.len();
        let view_toggle = view.clone();
        let mut pill_row = h_flex().gap(px(6.)).items_center().flex_wrap();
        pill_row = pill_row.child(
            div()
                .id(if ix == 1 {
                    gpui_kit::ElementId::from("sources-drawer-toggle")
                } else {
                    ("sources-drawer-toggle", ix).into()
                })
                .test_support()
                .aria_label(format!("Sources ({count})"))
                .cursor_pointer()
                .h(px(22.))
                .px(px(8.))
                .rounded(px(5.))
                .bg(if sources_open {
                    p.primary.opacity(0.14)
                } else {
                    p.elevated
                })
                .border_1()
                .border_color(if sources_open {
                    p.primary.opacity(0.45)
                } else {
                    p.border_subtle
                })
                .hover(|s| s.bg(p.sidebar_hover))
                .flex()
                .items_center()
                .gap(px(5.))
                .whitespace_nowrap()
                .flex_shrink_0()
                .on_click(move |_, _, cx| {
                    view_toggle.update(cx, |this, cx| {
                        if !this.state.expanded_sources.remove(&msg_id) {
                            this.state.expanded_sources.insert(msg_id);
                        }
                        this.scroller.update(cx, |s, cx| {
                            s.remeasure_items(ix..ix + 1, cx);
                        });
                        cx.notify();
                    });
                })
                .child(
                    Icon::new(if sources_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .text_color(if sources_open {
                        p.primary
                    } else {
                        p.muted_foreground
                    }),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(if sources_open {
                            p.primary
                        } else {
                            p.foreground
                        })
                        .whitespace_nowrap()
                        .child(format!("Sources ({count})")),
                ),
        );

        for cite in &citations {
            let cite_idx = cite.index;
            let view_pill = view.clone();
            pill_row = pill_row.child(
                div()
                    .id(if ix == 1 && cite_idx == 1 {
                        gpui_kit::ElementId::from("citation-pill-1")
                    } else {
                        ("citation-pill", ix * 32 + cite_idx).into()
                    })
                    .test_support()
                    .aria_label(format!("Citation [{cite_idx}] {}", cite.path))
                    .cursor_pointer()
                    .h(px(20.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .bg(p.primary.opacity(0.14))
                    .border_1()
                    .border_color(p.primary.opacity(0.35))
                    .hover(|s| s.bg(p.primary.opacity(0.22)))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .on_click(move |_, _, cx| {
                        view_pill.update(cx, |this, cx| {
                            this.state.expanded_sources.insert(msg_id);
                            this.scroller.update(cx, |s, cx| {
                                s.remeasure_items(ix..ix + 1, cx);
                            });
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.primary)
                            .child(format!("[{cite_idx}]")),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .text_color(p.muted_foreground)
                            .max_w(px(180.))
                            .truncate()
                            .child(format!("{}:{}", cite.path, cite.line)),
                    ),
            );
        }

        let mut drawer = v_flex().w_full().gap(px(6.)).child(pill_row);
        if sources_open {
            let mut list = v_flex()
                .id(if ix == 1 {
                    gpui_kit::ElementId::from("sources-drawer-panel")
                } else {
                    ("sources-drawer-panel", ix).into()
                })
                .test_support()
                .aria_label("Cited sources")
                .w_full()
                .rounded(px(8.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .overflow_hidden();
            for (c_ix, cite) in citations.iter().enumerate() {
                list = list.child(
                    v_flex()
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(3.))
                        .when(c_ix > 0, |this| {
                            this.border_t_1().border_color(p.border_subtle)
                        })
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(
                                    div()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(p.primary.opacity(0.16))
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.primary)
                                        .whitespace_nowrap()
                                        .child(format!("[{}]", cite.index)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.foreground)
                                        .truncate()
                                        .child(format!("{}:{}", cite.path, cite.line)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(p.muted_foreground)
                                .child(cite.excerpt.clone()),
                        ),
                );
            }
            drawer = drawer.child(list);
        }
        drawer
    });

    // Error banner if message failed
    let error_banner = match &msg.status {
        MessageStatus::Error(err) => Some(
            h_flex()
                .w_full()
                .px(px(12.))
                .py(px(8.))
                .rounded(px(6.))
                .bg(p.danger.opacity(0.10))
                .border_1()
                .border_color(p.danger.opacity(0.35))
                .gap(px(8.))
                .items_center()
                .child(
                    Icon::new(IconName::CircleAlert)
                        .small()
                        .text_color(p.danger),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.danger)
                        .child(err.clone()),
                ),
        ),
        _ => None,
    };

    // Inline MCP Tool Approval Cards
    let mut tool_cards = v_flex().w_full().gap(px(10.));
    for (tc_idx, tc) in msg.tool_calls.iter().enumerate() {
        let is_primary_pending = first_pending_call_id == Some(tc.id);
        let output_open = expanded_outputs.contains(&tc.id);
        let allowed = always_allow.contains(&tc.scoped_tool_key());
        tool_cards = tool_cards.child(render_tool_call_card(
            view,
            conv_id,
            msg_id,
            ix,
            tc_idx,
            tc,
            is_primary_pending,
            output_open,
            allowed,
            cx,
        ));
    }

    // Action row: branch switcher `< 2/3 >` stays visible; secondary actions reveal on row hover
    // for older messages while remaining immediately visible on the latest assistant message.
    let always_show_secondary = is_last && is_assistant;

    let branch_switcher = (sib_total > 1).then(|| {
        let view_prev = view.clone();
        let view_next = view.clone();
        let prev_id: gpui_kit::ElementId = if is_first_branched {
            "branch-prev".into()
        } else {
            ("branch-prev", ix).into()
        };
        let next_id: gpui_kit::ElementId = if is_first_branched {
            "branch-next".into()
        } else {
            ("branch-next", ix).into()
        };

        h_flex()
            .h(px(22.))
            .px(px(4.))
            .gap(px(2.))
            .rounded(px(5.))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border_subtle)
            .items_center()
            .flex_shrink_0()
            .child(
                Button::new(prev_id)
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronLeft)
                    .accessibility_label("Previous branch")
                    .disabled(sib_idx == 0)
                    .on_click(move |_, _, cx| {
                        view_prev.update(cx, |this, cx| {
                            this.switch_branch(conv_id, msg_id, -1, cx);
                        });
                    }),
            )
            .child(
                div()
                    .id(if is_first_branched {
                        gpui_kit::ElementId::from("branch-counter")
                    } else {
                        ("branch-counter", ix).into()
                    })
                    .test_support()
                    .aria_label(format!("{}/{}", sib_idx + 1, sib_total))
                    .px(px(4.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .child(format!("{}/{}", sib_idx + 1, sib_total)),
            )
            .child(
                Button::new(next_id)
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronRight)
                    .accessibility_label("Next branch")
                    .disabled(sib_idx + 1 >= sib_total)
                    .on_click(move |_, _, cx| {
                        view_next.update(cx, |this, cx| {
                            this.switch_branch(conv_id, msg_id, 1, cx);
                        });
                    }),
            )
    });

    let mut secondary_left = h_flex().items_center().gap(px(4.)).flex_wrap();

    if !is_user {
        let copy_text = msg.content.clone();
        let view_copy = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-copy", ix))
                .ghost()
                .xsmall()
                .icon(if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .label(if copied { "Copied" } else { "Copy" })
                .tooltip("Copy Markdown")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_text.clone()));
                    view_copy.update(cx, |this, cx| {
                        this.state.copied_message_id = Some(msg_id);
                        this.state.copied_plain_message_id = None;
                        cx.notify();
                    });
                }),
        );
    }

    if is_assistant {
        let plain_text = strip_markdown_plain(&msg.content);
        let view_copy_plain = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-copy-plain", ix))
                .ghost()
                .xsmall()
                .label(if copied_plain {
                    "Copied plain"
                } else {
                    "Copy plain"
                })
                .tooltip("Copy plain text without Markdown formatting")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(plain_text.clone()));
                    view_copy_plain.update(cx, |this, cx| {
                        this.state.copied_plain_message_id = Some(msg_id);
                        this.state.copied_message_id = None;
                        cx.notify();
                    });
                }),
        );

        let view_regen = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-regen", ix))
                .ghost()
                .xsmall()
                .icon(IconName::RefreshCw)
                .tooltip("Regenerate response")
                .on_click(move |_, _, cx| {
                    view_regen.update(cx, |this, _cx| {
                        let use_knowledge = this.state.knowledge_rag_enabled
                            && this.state.knowledge_folders.iter().any(|f| f.enabled);
                        this.emit_command(AppCommand::Regenerate {
                            conversation_id: conv_id,
                            assistant_message_id: msg_id,
                            provider_id: this.state.active_provider_id,
                            provider: this.state.active_provider,
                            model_id: this.state.active_model_id.clone(),
                            params: this.state.model_params.clone(),
                            use_knowledge,
                        });
                    });
                }),
        );

        let view_fork = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-fork", ix))
                .ghost()
                .xsmall()
                .icon(IconName::ExternalLink)
                .label("Fork")
                .tooltip("Fork new conversation from here")
                .on_click(move |_, _, cx| {
                    view_fork.update(cx, |this, _cx| {
                        this.emit_command(AppCommand::ForkConversation {
                            conversation_id: conv_id,
                            pivot_message_id: msg_id,
                            new_title: None,
                        });
                    });
                }),
        );
    }

    let word_tok_badge = (is_assistant && !msg.content.trim().is_empty()).then(|| {
        let words = word_count(&msg.content);
        let toks = msg
            .usage
            .map(|u| u.output_tokens as usize)
            .unwrap_or_else(|| estimate_tokens(&msg.content));
        div()
            .px(px(6.))
            .py(px(2.))
            .rounded(px(4.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border_subtle)
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .font_family(mono)
            .font_features(tabular_mono_features())
            .text_color(p.tertiary)
            .whitespace_nowrap()
            .flex_shrink_0()
            .child(format!("{words} words · {toks} tok"))
    });

    let secondary_strip = h_flex()
        .id(SharedString::from(format!("msg-actions-hover-{ix}")))
        .flex_1()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .flex_wrap()
        .opacity(if always_show_secondary { 1.0 } else { 0.0 })
        .group_hover(row_group.clone(), |s| s.opacity(1.0))
        .child(secondary_left)
        .when_some(word_tok_badge, |this, badge| this.child(badge));

    // For User turns, keep hover actions compact inline or below the bordered card so the card
    // itself stays tightly proportioned with symmetric vertical padding.
    let show_assistant_actions_row = !is_user || sib_total > 1;
    let actions_row = h_flex()
        .min_h(px(24.))
        .w_full()
        .items_center()
        .gap(px(6.))
        .flex_wrap()
        .when_some(branch_switcher, |this, sw| this.child(sw))
        .child(secondary_strip);

    // Subtle +3% luminance lifted surface for User turns (no chat bubbles, crisp 1px hairline)
    let user_card_bg = if p.is_dark {
        p.background.blend(p.elevated.opacity(0.55))
    } else {
        p.surface
    };

    let inner = if is_user {
        let user_card = v_flex()
            .w_full()
            .px(px(16.))
            .py(if compact { px(9.) } else { px(12.) })
            .gap(if compact { px(4.) } else { px(6.) })
            .rounded(px(8.))
            .bg(if highlighted {
                p.primary.opacity(0.10)
            } else {
                user_card_bg
            })
            .border_1()
            .border_color(if highlighted {
                p.primary.opacity(0.55)
            } else {
                p.border
            })
            .child(header)
            .child(body_el);

        v_flex()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .gap(px(4.))
            .child(user_card)
            .when(show_assistant_actions_row, |this| this.child(actions_row))
    } else {
        v_flex()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .gap(if compact { px(5.) } else { px(8.) })
            .when(highlighted, |this| {
                this.border_1()
                    .border_color(p.primary.opacity(0.55))
                    .rounded(px(8.))
                    .bg(p.primary.opacity(0.10))
                    .px(px(12.))
                    .py(px(8.))
            })
            .child(header)
            .when_some(reasoning_block, |this, block| this.child(block))
            .when(!msg.tool_calls.is_empty(), |this| this.child(tool_cards))
            .child(body_el)
            .when_some(sources_block, |this, src| this.child(src))
            .when_some(error_banner, |this, err| this.child(err))
            .child(div().pt(px(2.)).child(actions_row))
    };

    let user_py = if compact { px(5.) } else { px(8.) };
    let asst_py = if compact { px(10.) } else { px(14.) };

    // Unified px(24.) matching Composer outer padding
    div()
        .id(("msg-row", ix))
        .test_support()
        .group(row_group)
        .w_full()
        .px(px(24.))
        .py(if is_user { user_py } else { asst_py })
        .bg(p.background)
        .child(inner)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_tool_call_card(
    view: &Entity<ShaleRootView>,
    conv_id: ConversationId,
    msg_id: MessageId,
    row_ix: usize,
    tc_idx: usize,
    tc: &ToolCallRecord,
    is_primary_pending: bool,
    output_open: bool,
    always_allow: bool,
    cx: &App,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let tc_id = tc.id;
    let is_pending = tc.approval == ToolApprovalState::Pending;

    let state_tag = match &tc.approval {
        ToolApprovalState::Pending => {
            Tag::custom(p.warning.opacity(0.14), p.warning, p.warning.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child("Pending approval"),
                )
        }
        ToolApprovalState::Approved => {
            Tag::custom(p.success.opacity(0.14), p.success, p.success.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child("Approved"),
                )
        }
        ToolApprovalState::Denied { .. } => {
            Tag::custom(p.danger.opacity(0.14), p.danger, p.danger.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child("Denied"),
                )
        }
        ToolApprovalState::Cancelled { .. } => {
            Tag::custom(p.warning.opacity(0.14), p.warning, p.warning.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child("Cancelled"),
                )
        }
    };

    let approve_id: gpui_kit::ElementId = if is_primary_pending {
        "mcp-approve-btn".into()
    } else {
        ("mcp-approve", row_ix * 16 + tc_idx).into()
    };
    let deny_id: gpui_kit::ElementId = if is_primary_pending {
        "mcp-deny-btn".into()
    } else {
        ("mcp-deny", row_ix * 16 + tc_idx).into()
    };

    let view_approve = view.clone();
    let view_deny = view.clone();
    let view_allow = view.clone();
    let view_output = view.clone();
    let view_args = view.clone();
    let view_copy = view.clone();
    let args_preview = {
        let root = view.read(cx);
        let args_expanded = root.state.expanded_tool_args.contains(&tc.id);
        approval_args::cached_preview(
            &root.approval_preview_cache,
            tc.id,
            &tc.arguments,
            args_expanded,
        )
    };
    let args_truncated = args_preview.truncated();
    let size_label = args_preview.size_label();
    let truncation_label = args_preview.truncation_label();
    let hidden_label = args_preview.hidden_scalar_label();
    let show_expander = args_preview.show_expander();
    let expander_label = args_preview.expander_label();
    let mut args_aria = size_label.clone();
    if let Some(note) = &hidden_label {
        args_aria.push(' ');
        args_aria.push_str(note);
    }
    if let Some(note) = &truncation_label {
        args_aria.push(' ');
        args_aria.push_str(note);
    }
    args_aria.push(' ');
    args_aria.push_str(&args_preview.visible_text);
    let args_lines = args_preview.lines;
    let show_copy = !args_preview.nesting_truncated;
    let server_label = approval_args::visible_label(&tc.server_id);
    let tool_label = approval_args::visible_label(&tc.tool_name);
    let server_id_allow = tc.server_id.clone();
    let tool_name_allow = tc.tool_name.clone();
    let scoped_key_allow = tc.scoped_tool_key();

    v_flex()
        .id(("mcp-card", row_ix * 16 + tc_idx))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(if is_pending {
            p.warning.opacity(0.55)
        } else {
            p.border
        })
        .when(is_pending, |this| this.border_l_4())
        .overflow_hidden()
        .child(
            // Header strip (36px)
            h_flex()
                .h(px(36.))
                .px(px(12.))
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .min_w_0()
                        .child(Icon::new(IconName::SquareTerminal).small().text_color(
                            if is_pending {
                                p.warning
                            } else {
                                p.muted_foreground
                            },
                        ))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .whitespace_nowrap()
                                .child(server_label),
                        )
                        .child(div().text_size(px(12.)).text_color(p.tertiary).child("/"))
                        .child({
                            let tool_name_id: gpui_kit::ElementId = if is_primary_pending {
                                "mcp-tool-name".into()
                            } else {
                                ("mcp-tool-name", row_ix * 16 + tc_idx).into()
                            };
                            div()
                                .id(tool_name_id)
                                .test_support()
                                .aria_label(tool_label.clone())
                                .text_size(px(12.5))
                                .font_family(mono.clone())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .truncate()
                                .child(tool_label)
                        }),
                )
                .child(state_tag),
        )
        .child({
            let args_id: gpui_kit::ElementId = if is_primary_pending {
                "mcp-json-args".into()
            } else {
                ("mcp-json-args", row_ix * 16 + tc_idx).into()
            };
            let hidden_id: gpui_kit::ElementId = if is_primary_pending {
                "mcp-args-hidden-revealed".into()
            } else {
                ("mcp-args-hidden-revealed", row_ix * 16 + tc_idx).into()
            };
            let truncated_id: gpui_kit::ElementId = if is_primary_pending {
                "mcp-args-truncated".into()
            } else {
                ("mcp-args-truncated", row_ix * 16 + tc_idx).into()
            };
            let expand_id: gpui_kit::ElementId = if is_primary_pending {
                "mcp-args-expand".into()
            } else {
                ("mcp-args-expand", row_ix * 16 + tc_idx).into()
            };
            let copy_id: gpui_kit::ElementId = if is_primary_pending {
                "mcp-args-copy".into()
            } else {
                ("mcp-args-copy", row_ix * 16 + tc_idx).into()
            };
            let mut block = v_flex()
                .w_full()
                .min_w_0()
                .px(px(10.))
                .pt(px(8.))
                .pb(px(10.))
                .gap(px(6.))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(11.))
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(if args_truncated {
                            p.warning
                        } else {
                            p.muted_foreground
                        })
                        .whitespace_normal()
                        .child(size_label),
                );
            if let Some(note) = hidden_label.clone() {
                block = block.child(approval_note(hidden_id, note, p, mono.clone()));
            }
            block = block.child(render_syntax_json_box(
                &args_lines,
                args_id,
                args_aria,
                p,
                mono.clone(),
            ));
            if let Some(note) = truncation_label.clone() {
                block = block.child(approval_note(truncated_id, note, p, mono.clone()));
            }
            if show_copy || show_expander {
                block = block.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .gap(px(6.))
                        .items_center()
                        .when(show_copy, |row| {
                            row.child(
                                Button::new(copy_id)
                                    .ghost()
                                    .small()
                                    .icon(IconName::Copy)
                                    .label("Copy arguments")
                                    .accessibility_label("Copy tool arguments")
                                    .on_click(move |_, _, cx| {
                                        view_copy.update(cx, |this, cx| {
                                            let Some(text) =
                                                copy_tool_arguments(&this.state, tc_id)
                                            else {
                                                return;
                                            };
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                        });
                                    }),
                            )
                        })
                        .when(show_expander, |row| {
                            row.child(
                                Button::new(expand_id)
                                    .ghost()
                                    .small()
                                    .label(expander_label)
                                    .accessibility_label(if args_truncated {
                                        "Show hidden tool arguments"
                                    } else {
                                        "Show fewer tool arguments"
                                    })
                                    .on_click(move |_, _, cx| {
                                        view_args.update(cx, |this, cx| {
                                            if !this.state.expanded_tool_args.remove(&tc_id) {
                                                this.state.expanded_tool_args.insert(tc_id);
                                            }
                                            this.scroller.update(cx, |s, cx| {
                                                s.remeasure_items(row_ix..row_ix + 1, cx);
                                            });
                                            cx.notify();
                                        });
                                    }),
                            )
                        }),
                );
            }
            block
        })
        .when(is_pending, |this| {
            this.child(
                h_flex()
                    .px(px(12.))
                    .pb(px(10.))
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .flex_wrap()
                    .child(
                        Switch::new(("mcp-always-allow", row_ix * 16 + tc_idx))
                            .small()
                            .checked(always_allow)
                            .label(format!(
                                "Always allow {}/{}",
                                approval_args::visible_label(&tc.server_id),
                                approval_args::visible_label(&tc.tool_name),
                            ))
                            .on_change(move |checked, _, cx| {
                                let key = scoped_key_allow.clone();
                                let srv = server_id_allow.clone();
                                let tool = tool_name_allow.clone();
                                view_allow.update(cx, |this, cx| {
                                    if *checked {
                                        this.state.always_allow_tools.insert(key);
                                    } else {
                                        this.state.always_allow_tools.remove(&key);
                                    }
                                    this.emit_command(shale_core::AppCommand::SetToolAlwaysAllow {
                                        server_id: srv,
                                        tool_name: tool,
                                        allowed: *checked,
                                    });
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new(deny_id)
                                    .ghost()
                                    .danger()
                                    .small()
                                    .label("Deny")
                                    .accessibility_label("Deny tool call")
                                    .on_click(move |_, _, cx| {
                                        view_deny.update(cx, |this, cx| {
                                            this.deny_tool_call(
                                                conv_id,
                                                msg_id,
                                                tc_id,
                                                "Denied by user".into(),
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .child(kbd_chip(platform_shortcut("⌘⌫", "Ctrl+Bksp"), cx))
                            .child(
                                Button::new(approve_id)
                                    .primary()
                                    .small()
                                    .label("Approve")
                                    .accessibility_label("Approve tool call")
                                    .on_click(move |_, _, cx| {
                                        view_approve.update(cx, |this, cx| {
                                            this.approve_tool_call(conv_id, msg_id, tc_id, cx);
                                        });
                                    }),
                            )
                            .child(kbd_chip(platform_shortcut("⌘↵", "Ctrl+↵"), cx)),
                    ),
            )
        })
        .when_some(tc.output.as_ref(), |this, output| {
            let duration_label = tc
                .duration_ms()
                .map(|ms| format!("Output · {ms}ms"))
                .unwrap_or_else(|| "Output".into());
            let out_text = output.content.clone();
            let is_err = output.is_error;
            this.child(
                v_flex()
                    .px(px(12.))
                    .pb(px(10.))
                    .gap(px(6.))
                    .child(
                        div()
                            .id(("mcp-out-toggle", row_ix * 16 + tc_idx))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(if is_err { p.danger } else { p.muted_foreground })
                            .on_click(move |_, _, cx| {
                                view_output.update(cx, |this, cx| {
                                    if !this.state.expanded_tool_outputs.remove(&tc_id) {
                                        this.state.expanded_tool_outputs.insert(tc_id);
                                    }
                                    this.scroller.update(cx, |s, cx| {
                                        s.remeasure_items(row_ix..row_ix + 1, cx);
                                    });
                                    cx.notify();
                                });
                            })
                            .child(
                                Icon::new(if output_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall(),
                            )
                            .child(duration_label),
                    )
                    .when(output_open, |el| {
                        el.child(
                            div()
                                .id(("mcp-out-scroll", row_ix * 16 + tc_idx))
                                .w_full()
                                .overflow_x_scroll()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(6.))
                                .bg(p.muted)
                                .border_1()
                                .border_color(if is_err {
                                    p.danger.opacity(0.45)
                                } else {
                                    p.border_subtle
                                })
                                .text_size(px(11.5))
                                .font_family(mono.clone())
                                .text_color(if is_err { p.danger } else { p.muted_foreground })
                                .child(out_text),
                        )
                    }),
            )
        })
}

/// Renders a 48x14px live token-rate sparkline canvas for active streaming turns.
fn render_sparkline(samples: Vec<f32>, stroke_color: Hsla) -> impl IntoElement {
    canvas(
        move |_bounds, _window, _cx| samples,
        move |bounds, samples, window, _cx| {
            if samples.len() < 2 {
                return;
            }
            let min_v = samples.iter().copied().fold(f32::INFINITY, f32::min);
            let max_v = samples.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let span = (max_v - min_v).max(10.0);
            let w: f32 = bounds.size.width.into();
            let h: f32 = bounds.size.height.into();
            if w <= 1.0 || h <= 1.0 {
                return;
            }
            let step_x = w / (samples.len() - 1) as f32;
            let mut builder = PathBuilder::stroke(px(1.25));
            for (i, val) in samples.iter().enumerate() {
                let x = bounds.origin.x + px(i as f32 * step_x);
                let norm = ((val - min_v) / span).clamp(0.0, 1.0);
                let y = bounds.origin.y + px(h - 1.5 - norm * (h - 3.0));
                if i == 0 {
                    builder.move_to(point(x, y));
                } else {
                    builder.line_to(point(x, y));
                }
            }
            if let Ok(path) = builder.build() {
                window.paint_path(path, stroke_color);
            }
        },
    )
    .w(px(48.))
    .h(px(14.))
}

/// Shared corner action bar for Markdown fenced code blocks (`lang` pill + `Copy` button).
pub fn code_block_copy_actions(
    block: &gpui_kit::base::text::CodeBlock,
    _window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let code = block.code();
    let lang = block
        .lang()
        .map(|l| l.to_lowercase())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "code".into());
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    h_flex()
        .gap(px(6.))
        .items_center()
        .px(px(4.))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(lang),
        )
        .child(
            Button::new("copy-code-block")
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .label("Copy")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(code.to_string()));
                }),
        )
}

/// Warning line for a partial argument preview or a revealed hidden scalar.
fn approval_note(
    id: impl Into<gpui_kit::ElementId>,
    text: impl Into<SharedString>,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    div()
        .id(id)
        .test_support()
        .w_full()
        .min_w_0()
        .px(px(8.))
        .py(px(6.))
        .rounded(px(6.))
        .bg(p.warning.opacity(0.12))
        .border_1()
        .border_color(p.warning.opacity(0.45))
        .text_size(px(11.5))
        .font_family(mono)
        .text_color(p.warning)
        .whitespace_normal()
        .child(text.into())
}

/// Copies the original tool arguments, the payload the gate will run.
fn copy_tool_arguments(
    state: &crate::state::ShaleUiState,
    id: shale_core::ToolCallId,
) -> Option<String> {
    let arguments = state.active_messages().into_iter().find_map(|message| {
        message
            .tool_calls
            .iter()
            .find(|call| call.id == id)
            .map(|call| call.arguments.clone())
    })?;
    if approval_args::arguments_too_deep(&arguments) {
        return None;
    }
    serde_json::to_string_pretty(&arguments).ok()
}

/// Renders typed argument spans that soft-wrap inside the card.
///
/// Rows come from [`approval_args::preview_tool_arguments`]. Each row is one
/// text run, so a trailing comma stays next to its value. The box does not
/// scroll horizontally: a scroller would hide the tail of a padded command.
fn render_syntax_json_box(
    lines: &[approval_args::ArgLine],
    id: impl Into<gpui_kit::ElementId>,
    aria_label: impl Into<SharedString>,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    let mut box_el = v_flex()
        .id(id)
        .test_support()
        .aria_label(aria_label)
        .w_full()
        .min_w_0()
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(p.muted)
        .border_1()
        .border_color(p.border_subtle)
        .font_family(mono)
        .text_size(px(12.))
        .line_height(px(17.))
        .text_color(p.syntax_punct);

    for line in lines {
        box_el = box_el.child(render_arg_line(line, p));
    }

    box_el
}

fn render_arg_line(line: &approval_args::ArgLine, p: ShalePalette) -> impl IntoElement {
    let mut text = String::new();
    let mut highlights = Vec::new();
    for span in &line.spans {
        let start = text.len();
        text.push_str(&span.text);
        let end = text.len();
        if start == end {
            continue;
        }
        let color = match span.kind {
            approval_args::ArgSpanKind::Whitespace | approval_args::ArgSpanKind::Punct => {
                p.syntax_punct
            }
            approval_args::ArgSpanKind::Key => p.syntax_key,
            approval_args::ArgSpanKind::String => p.syntax_string,
            approval_args::ArgSpanKind::Literal => p.syntax_number,
            approval_args::ArgSpanKind::Chip | approval_args::ArgSpanKind::Omission => p.warning,
        };
        highlights.push((start..end, HighlightStyle::from(color)));
    }
    div()
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .child(StyledText::new(text).with_highlights(highlights))
}

/// Builds Shale's [`TextViewStyle`] with horizontal-scroll nowrap code blocks, adaptive tables, and tight headings.
#[must_use]
pub fn build_markdown_style(p: ShalePalette) -> TextViewStyle {
    let mut code_block = StyleRefinement::default()
        .max_h(px(400.))
        .pt(px(26.))
        .pb(px(10.))
        .px(px(12.))
        .rounded(px(8.))
        .border_1()
        .border_color(p.border)
        .bg(p.muted);
    code_block.overflow.x = Some(Overflow::Scroll);
    code_block.overflow.y = Some(Overflow::Scroll);
    code_block.text.white_space = Some(gpui_kit::WhiteSpace::Nowrap);

    let mut table = StyleRefinement::default()
        .rounded(px(8.))
        .border_1()
        .border_color(p.border);
    table.overflow.x = Some(Overflow::Scroll);

    let table_head = StyleRefinement::default().bg(p.muted);

    TextViewStyle::default()
        .paragraph_gap(gpui_kit::rems(0.65))
        .heading_font_size(|level, _base| match level {
            1 => px(20.),
            2 => px(17.),
            3 => px(15.),
            4 => px(14.),
            _ => Pixels::from(13.5),
        })
        .code_block(code_block)
        .table(table)
        .table_head(table_head)
}

/// Builds Shale's hanging blockquote container refinement (`border_l_2` primary accent + `14px` indent).
#[must_use]
pub fn build_blockquote_style(p: ShalePalette) -> StyleRefinement {
    StyleRefinement::default()
        .border_l_2()
        .border_color(p.primary.opacity(0.55))
        .pl(px(14.))
        .ml(px(-2.))
        .text_color(p.muted_foreground)
}

fn friendly_model_name(model_id: &str) -> String {
    match model_id {
        "claude-opus-5-5" | "claude-opus-5.5" | "anthropic/claude-opus-5.5" => {
            "Claude Opus 5.5".into()
        }
        "claude-sonnet-5-5" | "claude-sonnet-5.5" | "anthropic/claude-sonnet-5.5" => {
            "Claude Sonnet 5.5".into()
        }
        "claude-haiku-5-5" | "claude-haiku-5.5" | "anthropic/claude-haiku-5.5" => {
            "Claude Haiku 5.5".into()
        }
        "claude-fable-5-2" | "claude-fable-5.2" | "anthropic/claude-fable-5.2" => {
            "Claude Fable 5.2".into()
        }
        "gpt-6.3-astra" | "openai/gpt-6.3-astra" => "GPT-6.3 Astra".into(),
        "gpt-6.2-sol" | "openai/gpt-6.2-sol" => "GPT-6.2 Sol".into(),
        "gpt-6.1-terra" | "openai/gpt-6.1-terra" => "GPT-6.1 Terra".into(),
        "gpt-6-luna" | "openai/gpt-6-luna" => "GPT-6 Luna".into(),
        "gemini-4-carbon" | "google/gemini-4-carbon" => "Gemini 4 Carbon".into(),
        "gemini-4-neon" | "google/gemini-4-neon" => "Gemini 4 Neon".into(),
        "gemini-4-hydrogen" | "google/gemini-4-hydrogen" => "Gemini 4 Hydrogen".into(),
        "qwen4:35b-a3b" => "Qwen 4 35B A3B".into(),
        // Older ids still appear on imported and historical threads.
        "claude-sonnet-4-20250514" => "Claude Sonnet 4".into(),
        "claude-opus-4-20250514" => "Claude Opus 4".into(),
        "gpt-4.1" => "GPT-4.1".into(),
        "gpt-4.1-mini" => "GPT-4.1 Mini".into(),
        "gpt-4o" => "GPT-4o".into(),
        "o4-mini" => "o4-mini".into(),
        "gemini-2.5-pro" => "Gemini 2.5 Pro".into(),
        "gemini-2.5-flash" => "Gemini 2.5 Flash".into(),
        "llama3.3:70b" => "Llama 3.3 70B".into(),
        other => title_case_model_id(other),
    }
}

/// Turns an unknown model id into a readable label (`claude-haiku-5-5` → `Claude Haiku 5 5`).
fn title_case_model_id(model_id: &str) -> String {
    let bare = model_id.rsplit('/').next().unwrap_or(model_id);
    bare.split(['-', '_', ':'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) if first.is_ascii_alphabetic() => {
                    let mut titled = String::new();
                    titled.push(first.to_ascii_uppercase());
                    titled.push_str(chars.as_str());
                    titled
                }
                Some(first) => {
                    let mut titled = String::new();
                    titled.push(first);
                    titled.push_str(chars.as_str());
                    titled
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
