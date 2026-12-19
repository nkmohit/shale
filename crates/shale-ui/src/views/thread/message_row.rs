//! Virtualized chat message row renderer (header, telemetry, body, artifacts, and row actions).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{MessageStatus, ProviderKind, Role};

use crate::motion::render_streaming_caret;
use crate::state::InChatFindField;
use crate::theme::{
    ShalePalette, format_number, format_usd, provider_dot_color, provider_short_badge,
    tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::rich_blocks::RichMessageBodyProps;

use super::branch_switcher::{
    BranchSwitcherProps, ReasoningRowData, RowDisclosureCtx, SecondaryActionsProps,
    render_branch_switcher, render_reasoning_block, render_secondary_actions_strip,
    render_sources_block,
};
use super::find_bar::{HighlightedBodyProps, render_highlighted_message_body};
use super::markdown::{format_tokens_per_sec, friendly_model_name, render_sparkline};
use super::tool_cards::{ToolCallCardProps, render_tool_call_card};

pub(super) fn render_message_row(
    view: &Entity<ShaleRootView>,
    ix: usize,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let row_group: SharedString = format!("msg-row-grp-{ix}").into();

    // Build all elements that only need `&App` while borrowing `&Message` directly from the
    // active tree via `ActivePathCache`, avoiding per-frame path rebuilds, sibling `Vec`
    // allocations, `Message` clones, and `HashSet` clones.
    let (
        conv_id,
        msg_id,
        is_user,
        compact,
        highlighted,
        show_assistant_actions_row,
        header,
        body_el,
        error_banner,
        actions_row,
        reasoning_info,
        citations_info,
        tool_calls_info,
    ) = {
        let root = view.read(cx);
        let Some(tree) = root.state.active_tree.as_ref() else {
            return div().into_any_element();
        };
        let Some(node) = root.state.active_path_node(ix) else {
            return div().into_any_element();
        };
        let Some(msg) = tree.get(node.message_id) else {
            return div().into_any_element();
        };

        let conv_id = tree.conversation().id;
        let msg_id = node.message_id;
        let sib_idx = node.sibling_index;
        let sib_total = node.sibling_count;
        let is_first_branched = root.state.first_branched_row() == Some(ix);
        let first_pending_call_id = root.state.first_pending_tool_call_id();
        let is_last = ix + 1 == root.state.active_message_count();

        let is_user = msg.role == Role::User;
        let is_assistant = msg.role == Role::Assistant;
        let is_streaming = matches!(
            msg.status,
            MessageStatus::Pending | MessageStatus::Streaming
        );
        let is_cancelled = matches!(msg.status, MessageStatus::Cancelled);

        let copied = root.state.copied_message_id == Some(msg_id);
        let copied_plain = root.state.copied_plain_message_id == Some(msg_id);
        let highlighted = root.state.highlighted_message_id == Some(msg_id);
        let compact = root.state.compact_density;
        let show_timestamps = root.state.show_timestamps;
        let find_active =
            root.state.in_chat_find_open && !root.state.in_chat_find_query.trim().is_empty();
        let active_find_ix = root.state.in_chat_find_current;
        let content_find_matches = if find_active {
            root.state
                .in_chat_find_matches_for_message(msg_id, InChatFindField::Content)
        } else {
            Vec::new()
        };

        let timestamp = msg.created_at.format("%H:%M").to_string();

        // Header bar
        let role_glyph = if is_user {
            div()
                .size(px(16.))
                .rounded_md()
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
                .size(px(16.))
                .rounded_md()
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

        let stopped_badge = is_cancelled.then(|| {
            div()
                .id(SharedString::from(format!("msg-stopped-badge-{ix}")))
                .test_support()
                .aria_label("Stopped")
                .flex_shrink_0()
                .child(
                    Tag::custom(p.warning.opacity(0.14), p.warning, p.warning.opacity(0.45))
                        .outline()
                        .small()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .whitespace_nowrap()
                                .child("Stopped"),
                        ),
                )
        });

        // Assistant telemetry strip (tabular mono >= 11px Medium)
        let mut telemetry = h_flex().gap(px(6.)).items_center().flex_shrink_0();
        if is_assistant && is_streaming {
            let reduced_motion = root.is_reduced_motion(cx);
            let sparkline_samples = root.state.token_rate_samples.clone();
            let current_tps = sparkline_samples
                .last()
                .copied()
                .filter(|&tps| tps.is_finite() && tps >= 0.5)
                .or_else(|| {
                    msg.latency
                        .map(|l| l.tokens_per_sec as f32)
                        .filter(|&tps| tps.is_finite() && tps >= 0.5)
                });
            let streaming_label = current_tps
                .and_then(|tps| format_tokens_per_sec(f64::from(tps)))
                .unwrap_or_else(|| "Streaming…".into());
            telemetry = telemetry
                .child(
                    h_flex()
                        .id(SharedString::from(format!("streaming-tps-badge-{ix}")))
                        .test_support()
                        .aria_label(if reduced_motion {
                            format!("Streaming rate {streaming_label} (reduced motion)")
                        } else {
                            format!("Streaming rate {streaming_label}")
                        })
                        .h(px(20.))
                        .px(px(6.))
                        .gap(px(6.))
                        .rounded(px(5.))
                        .bg(p.primary.opacity(0.10))
                        .border_1()
                        .border_color(p.primary.opacity(0.28))
                        .items_center()
                        .flex_shrink_0()
                        .when(!reduced_motion, |this| {
                            this.child(render_sparkline(sparkline_samples, p.primary))
                        })
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.primary)
                                .whitespace_nowrap()
                                .child(streaming_label),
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
                if let Some(tps_label) = format_tokens_per_sec(lat.tokens_per_sec) {
                    parts.push(tps_label);
                }
            }
            if let Some(usage) = msg.usage {
                parts.push(format!("{} tok", format_number(usage.total_tokens())));
                if let Some(cost) = msg.estimated_cost_usd() {
                    parts.push(format_usd(cost));
                }
            }
            if !parts.is_empty() {
                let telemetry_text = parts.join(" · ");
                telemetry = telemetry.child(
                    div()
                        .id(SharedString::from(format!("msg-telemetry-{ix}")))
                        .test_support()
                        .aria_label(telemetry_text.clone())
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child(telemetry_text),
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
                let view_copy = view.clone();
                let view_edit = view.clone();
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
                                    view_copy.update(cx, |this, cx| {
                                        if let Some(text) = this
                                            .state
                                            .active_tree
                                            .as_ref()
                                            .and_then(|t| t.get(msg_id))
                                            .map(|m| m.content.clone())
                                        {
                                            cx.write_to_clipboard(
                                                gpui_kit::ClipboardItem::new_string(text),
                                            );
                                            this.state.copied_message_id = Some(msg_id);
                                            this.state.copied_plain_message_id = None;
                                            cx.notify();
                                        }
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
                                        if let Some(content_for_edit) = this
                                            .state
                                            .active_tree
                                            .as_ref()
                                            .and_then(|t| t.get(msg_id))
                                            .map(|m| m.content.clone())
                                        {
                                            this.state.editing_message_id = Some(msg_id);
                                            this.composer_input.update(cx, |s, cx| {
                                                s.set_value(content_for_edit, window, cx);
                                                s.focus(window, cx);
                                            });
                                            cx.notify();
                                        }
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
            .h(px(20.))
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .min_w_0()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(role_glyph)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .truncate()
                            .child(role_name),
                    )
                    .when_some(provider_tag, |this, tag| this.child(tag))
                    .when_some(stopped_badge, |this, badge| this.child(badge)),
            )
            .child(telemetry);

        // Body content: Markdown + native LaTeX Math display cards + native Mermaid vector diagrams,
        // or highlighted StyledText runs when In-Chat Find matches occurrences inside this message.
        let reduced_motion = root.is_reduced_motion(cx);
        let prose_size_px = root.state.prose_size_px;
        let line_height = root.state.line_height;
        let raw_body_el = if content_find_matches.is_empty() {
            let shared_content: SharedString = if msg.content.is_empty() {
                SharedString::new_static("")
            } else {
                SharedString::from(root.state.message_content_shared(msg_id, &msg.content))
            };
            crate::views::rich_blocks::render_rich_message_body(
                RichMessageBodyProps {
                    msg_id,
                    row_ix: ix,
                    content: shared_content,
                    is_assistant,
                    is_streaming,
                    reduced_motion,
                    workspace: Some(view.downgrade()),
                    prose_size_px,
                    line_height,
                    p,
                },
                cx,
            )
        } else {
            render_highlighted_message_body(
                HighlightedBodyProps {
                    msg_id,
                    row_ix: ix,
                    content: &msg.content,
                    matches: &content_find_matches,
                    active_match_ix: active_find_ix,
                    is_assistant,
                    is_streaming,
                    reduced_motion,
                    prose_size_px,
                    line_height,
                    p,
                },
                cx,
            )
        };
        let msg_artifacts = if is_assistant {
            shale_core::extract_message_artifacts(msg)
        } else {
            Vec::new()
        };
        let artifact_pills_el = (!msg_artifacts.is_empty()).then(|| {
            let mut pills = h_flex().w_full().flex_wrap().gap(px(6.)).pt(px(4.));
            for (pill_idx, art) in msg_artifacts.into_iter().enumerate() {
                let ws = view.downgrade();
                let art_title = art.title.clone();
                let art_lang = art.language.clone();
                let art_content = art.content.clone();
                let art_lines = art.line_count;
                let pill_id: SharedString =
                    format!("artifact-pill-{}-{pill_idx}", msg_id.as_uuid()).into();
                let meta_tag = art.language.as_deref().unwrap_or("artifact").to_owned();
                pills = pills.child(
                    h_flex()
                        .id(pill_id)
                        .test_support()
                        .items_center()
                        .gap(px(6.))
                        .px(px(9.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|s| s.border_color(p.primary.opacity(0.65)).bg(p.elevated))
                        .on_click(move |_, window, cx| {
                            let info = art_lang.clone().map(|l| {
                                if art_title.contains('.') {
                                    format!("{l}:{art_title}")
                                } else {
                                    l
                                }
                            });
                            let _ = ws.update(cx, |this, cx| {
                                this.open_artifact_from_code_block(
                                    msg_id,
                                    info.clone(),
                                    art_content.clone(),
                                    window,
                                    cx,
                                );
                            });
                        })
                        .child(Icon::new(IconName::FileText).xsmall().text_color(p.primary))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .child(art.title),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .child(format!("{meta_tag} · {art_lines}L")),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.primary)
                                .child("Open"),
                        ),
                );
            }
            pills
        });
        let body_line_height = root.state.line_height.clamp(1.3, 1.9);
        let body_el = if (is_assistant && is_streaming) || artifact_pills_el.is_some() {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(4.))
                .line_height(gpui_kit::relative(body_line_height))
                .child(raw_body_el)
                .when(is_assistant && is_streaming, |this| {
                    this.child(render_streaming_caret(
                        SharedString::from(format!("stream-caret-msg-{}", msg_id.as_uuid())),
                        p.primary,
                        reduced_motion,
                    ))
                })
                .when_some(artifact_pills_el, |this, pills| this.child(pills))
                .into_any_element()
        } else {
            div()
                .w_full()
                .min_w_0()
                .line_height(gpui_kit::relative(body_line_height))
                .child(raw_body_el)
                .into_any_element()
        };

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

        // Action row: branch switcher `< 2/3 >` stays visible; secondary actions reveal on row hover
        // for older messages while remaining immediately visible on the latest or stopped assistant message.
        let always_show_secondary = is_assistant && (is_last || is_cancelled);

        let branch_switcher = (sib_total > 1).then(|| {
            render_branch_switcher(
                view,
                BranchSwitcherProps {
                    conv_id,
                    msg_id,
                    ix,
                    sib_idx,
                    sib_total,
                    is_first_branched,
                    p,
                    mono: mono.clone(),
                },
            )
        });

        let secondary_strip = render_secondary_actions_strip(
            view,
            SecondaryActionsProps {
                conv_id,
                msg_id,
                msg,
                ix,
                is_user,
                is_assistant,
                is_cancelled,
                copied,
                copied_plain,
                always_show_secondary,
                row_group: row_group.clone(),
                p,
                mono: &mono,
            },
        );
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

        // Extract only optional sub-blocks that require `&mut App` (focus handles / tool cards).
        let reasoning_info = msg.reasoning.as_ref().map(|reasoning| {
            let open = root.state.expanded_reasoning.contains(&msg_id);
            let tok_hint = msg
                .usage
                .map(|u| u.reasoning_tokens)
                .filter(|&t| t > 0)
                .map(|t| format!("Thought · {t} tok"))
                .unwrap_or_else(|| "Thought process".into());
            let find_matches = if open && find_active {
                root.state
                    .in_chat_find_matches_for_message(msg_id, InChatFindField::Reasoning)
            } else {
                Vec::new()
            };
            ReasoningRowData {
                tok_hint,
                open,
                text: if open {
                    reasoning.clone()
                } else {
                    String::new()
                },
                find_matches,
                active_find_ix,
            }
        });

        let citations_info = root
            .state
            .message_citations
            .get(&msg_id)
            .filter(|c| !c.is_empty())
            .map(|c| (c.clone(), root.state.expanded_sources.contains(&msg_id)));

        let tool_calls_info = if msg.tool_calls.is_empty() {
            Vec::new()
        } else {
            msg.tool_calls
                .iter()
                .map(|tc| {
                    let is_primary_pending = first_pending_call_id == Some(tc.id);
                    let output_open = root.state.expanded_tool_outputs.contains(&tc.id);
                    let allowed = root
                        .state
                        .always_allow_tools
                        .contains(&tc.scoped_tool_key());
                    (tc.clone(), is_primary_pending, output_open, allowed)
                })
                .collect()
        };

        (
            conv_id,
            msg_id,
            is_user,
            compact,
            highlighted,
            show_assistant_actions_row,
            header,
            body_el,
            error_banner,
            actions_row,
            reasoning_info,
            citations_info,
            tool_calls_info,
        )
    };

    let disclosure_ctx = RowDisclosureCtx {
        msg_id,
        ix,
        p,
        mono: &mono,
    };

    // Optional collapsible reasoning disclosure
    let reasoning_block =
        reasoning_info.map(|info| render_reasoning_block(view, &disclosure_ctx, info, window, cx));

    // Clickable `[1]` citation pills + collapsible `Sources (N)` drawer
    let sources_block = citations_info.map(|(citations, sources_open)| {
        render_sources_block(view, &disclosure_ctx, citations, sources_open, window, cx)
    });

    // Inline MCP Tool Approval Cards
    let has_tool_calls = !tool_calls_info.is_empty();
    let mut tool_cards = v_flex().w_full().gap(px(10.));
    for (tc_idx, (tc, is_primary_pending, output_open, allowed)) in
        tool_calls_info.iter().enumerate()
    {
        tool_cards = tool_cards.child(render_tool_call_card(
            view,
            ToolCallCardProps {
                conv_id,
                msg_id,
                row_ix: ix,
                tc_idx,
                tc,
                is_primary_pending: *is_primary_pending,
                output_open: *output_open,
                always_allow: *allowed,
            },
            window,
            cx,
        ));
    }

    let row_gap = if compact { px(4.) } else { px(6.) };
    let inner = if is_user {
        v_flex()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .gap(row_gap)
            .child(header)
            .child(body_el)
            .when(show_assistant_actions_row, |this| this.child(actions_row))
    } else {
        v_flex()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .gap(row_gap)
            .child(header)
            .when_some(reasoning_block, |this, block| this.child(block))
            .when(has_tool_calls, |this| this.child(tool_cards))
            .child(body_el)
            .when_some(sources_block, |this, src| this.child(src))
            .when_some(error_banner, |this, err| this.child(err))
            .child(div().pt(px(2.)).child(actions_row))
    };

    let user_py = if compact { px(6.) } else { px(8.) };
    let asst_py = if compact { px(8.) } else { px(10.) };
    let row_bg = if highlighted {
        p.primary.opacity(0.12)
    } else if is_user {
        p.surface
    } else {
        p.background
    };

    // Full-width rows with a hairline, matching `list_example` (`border_b_1`, `text_sm`).
    div()
        .id(("msg-row", ix))
        .test_support()
        .group(row_group)
        .w_full()
        .px_4()
        .py(if is_user { user_py } else { asst_py })
        .text_sm()
        .border_b_1()
        .border_color(p.border_subtle)
        .bg(row_bg)
        .child(inner)
        .into_any_element()
}
