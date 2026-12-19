//! Inline MCP tool approval cards, argument previews, and output disclosures.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, ClipboardItem, Entity, FontWeight, HighlightStyle, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, StyledText, Window, div, prelude::*, px,
};
use shale_core::{ConversationId, MessageId, ToolApprovalState, ToolCallRecord};

use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, kbd_chip, platform_shortcut, tabular_mono_features,
};
use crate::views::{ShaleRootView, approval_args, keyed_focus_handle, tool_output_preview};

/// Inputs required to render an inline MCP tool call approval/output card.
pub(super) struct ToolCallCardProps<'a> {
    pub(super) conv_id: ConversationId,
    pub(super) msg_id: MessageId,
    pub(super) row_ix: usize,
    pub(super) tc_idx: usize,
    pub(super) tc: &'a ToolCallRecord,
    pub(super) is_primary_pending: bool,
    pub(super) output_open: bool,
    pub(super) always_allow: bool,
}

pub(super) fn render_tool_call_card(
    view: &Entity<ShaleRootView>,
    props: ToolCallCardProps<'_>,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let ToolCallCardProps {
        conv_id,
        msg_id,
        row_ix,
        tc_idx,
        tc,
        is_primary_pending,
        output_open,
        always_allow,
    } = props;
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
                            .when(is_primary_pending, |this| {
                                this.child(kbd_chip(platform_shortcut("⌘⌫", "Ctrl+Bksp"), cx))
                            })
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
                            .when(is_primary_pending, |this| {
                                this.child(kbd_chip(platform_shortcut("⌘↵", "Ctrl+↵"), cx))
                            }),
                    ),
            )
        })
        .when_some(tc.output.as_ref(), |this, output| {
            let duration_label = tc
                .duration_ms()
                .map(|ms| format!("Output · {ms}ms"))
                .unwrap_or_else(|| "Output".into());
            let is_err = output.is_error;
            let out_toggle_focus =
                keyed_focus_handle(("focus-mcp-out-toggle", row_ix * 16 + tc_idx), window, cx);
            let expanded_preview = if output_open {
                let root = view.read(cx);
                Some(tool_output_preview::cached_preview(
                    &root.tool_output_preview_cache,
                    tc_id,
                    &output.content,
                ))
            } else {
                None
            };
            let view_copy_output = view.clone();
            this.child(
                v_flex()
                    .px(px(12.))
                    .pb(px(10.))
                    .gap(px(6.))
                    .child(
                        div()
                            .id(("mcp-out-toggle", row_ix * 16 + tc_idx))
                            .test_support()
                            .aria_label(duration_label.clone())
                            .track_focus(&out_toggle_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .cursor_pointer()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(gpui_kit::transparent_black())
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(if is_err { p.danger } else { p.muted_foreground })
                            .shale_focus_ring(p)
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
                    .when_some(expanded_preview, |el, preview| {
                        let truncation_note = preview.truncation_label();
                        let preview_text = preview.text;
                        let out_box = div()
                            .id(("mcp-out-scroll", row_ix * 16 + tc_idx))
                            .test_support()
                            .aria_label(preview_text.clone())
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
                            .child(preview_text);
                        el.child(out_box).when_some(truncation_note, |el, note| {
                            el.child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .child(approval_note(
                                        ("mcp-out-truncated", row_ix * 16 + tc_idx),
                                        note,
                                        p,
                                        mono.clone(),
                                    ))
                                    .child(
                                        Button::new(("mcp-out-copy", row_ix * 16 + tc_idx))
                                            .ghost()
                                            .small()
                                            .icon(IconName::Copy)
                                            .label("Copy full output")
                                            .accessibility_label("Copy full tool output")
                                            .on_click(move |_, _, cx| {
                                                view_copy_output.update(cx, |this, cx| {
                                                    let Some(text) =
                                                        copy_tool_output(&this.state, tc_id)
                                                    else {
                                                        return;
                                                    };
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(text),
                                                    );
                                                });
                                            }),
                                    ),
                            )
                        })
                    }),
            )
        })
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

/// Copies the full un-truncated tool output on demand.
fn copy_tool_output(
    state: &crate::state::ShaleUiState,
    id: shale_core::ToolCallId,
) -> Option<String> {
    state.active_messages().into_iter().find_map(|message| {
        message
            .tool_calls
            .iter()
            .find(|call| call.id == id)
            .and_then(|call| call.output.as_ref())
            .map(|out| out.content.clone())
    })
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
