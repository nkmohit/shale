//! The card of a tool call.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, ClipboardItem, Entity, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, StyledText, div, prelude::*, px,
};
use shale_core::{
    ConversationId, McpToolAnnotations, McpToolHint, MessageId, ToolApprovalState, ToolCallRecord,
};

use crate::state::find_case_insensitive_ranges;
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, kbd_chip, tabular_mono_features,
    text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::{ShaleRootView, approval_args};

use super::find_bar::build_in_chat_highlight_styles;
use super::message_row::{ToolCardData, ToolCardImages};
use super::tool_arguments::{
    copy_tool_arguments, copy_tool_output, render_syntax_json_box, render_tool_hints,
};

/// Shown on the approval card in place of the key hints while the composer holds a draft.
const SHORTCUTS_OFF_NOTE: &str = "Shortcuts off: unsent draft";
/// Room for [`SHORTCUTS_OFF_NOTE`] at its 11px text size.
const SHORTCUTS_OFF_NOTE_MIN_WIDTH: f32 = 170.;

/// Keeps non-macOS approval shortcut chips compact (`Ctrl+Bksp`, `Ctrl+↵`) so the tool card
/// action row does not wrap on narrower thread widths while still reflecting live keybindings.
fn compact_approval_chip_label(label: String) -> String {
    if cfg!(target_os = "macos") || (!label.contains("Backspace") && !label.contains("Enter")) {
        return label;
    }
    label.replace("Backspace", "Bksp").replace("Enter", "↵")
}

/// One tool call and its place in the thread.
pub(super) struct ToolCallCardProps<'a> {
    pub(super) conv_id: ConversationId,
    pub(super) msg_id: MessageId,
    pub(super) row_ix: usize,
    pub(super) tc_idx: usize,
    pub(super) card: ToolCardData<'a>,
    pub(super) images: ToolCardImages,
    /// Set exactly when the call has an output.
    pub(super) out_toggle_focus: Option<&'a FocusHandle>,
}

pub(super) fn render_tool_call_card(
    view: &Entity<ShaleRootView>,
    props: ToolCallCardProps<'_>,
    cx: &App,
) -> impl IntoElement {
    let ToolCallCardProps {
        conv_id,
        msg_id,
        row_ix,
        tc_idx,
        card,
        images,
        out_toggle_focus,
    } = props;

    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let ToolCardData {
        id: tc_id,
        server_id,
        tool_name,
        destination,
        approval,
        message_in_progress,
        suspended_grant,
        args_preview,
        output,
        is_primary_pending,
        always_allow,
        always_allow_staged,
        auto_approved,
        name_find_matches,
        find_query,
        active_find_ix,
    } = card;
    let output_row = output.zip(out_toggle_focus);
    let is_live_pending = *approval == ToolApprovalState::Pending && message_in_progress;
    // Only advertise the shortcut keys while they really answer this call. The chips keep their
    // space: a click on a button moves focus, and the button must not shift between mouse down
    // and mouse up.
    let show_shortcut_chips = view.read(cx).approval_hints_visible;
    let draft_blocks_shortcuts =
        is_live_pending && is_primary_pending && view.read(cx).composer_holds_draft(cx);
    let shortcut_chip = move |id: &'static str, label: String, cx: &App| {
        div()
            .id(id)
            .test_support()
            .when(!show_shortcut_chips, |this| this.invisible())
            .child(kbd_chip(label, cx))
    };
    // A denied call never ran, so its auto-approval is not worth reporting.
    let ran_auto_approved = auto_approved
        && matches!(
            approval,
            ToolApprovalState::Approved | ToolApprovalState::Cancelled { .. }
        );

    let state_label = match approval {
        ToolApprovalState::Pending if message_in_progress => "Pending approval",
        ToolApprovalState::Pending => "Interrupted",
        ToolApprovalState::Approved => "Approved",
        ToolApprovalState::Denied { .. } => "Denied",
        ToolApprovalState::Cancelled { .. } => "Cancelled",
    };
    let state_tag = match approval {
        ToolApprovalState::Pending if message_in_progress => Tag::custom(
            p.warning_tint(0.14),
            p.warning_on_tint,
            p.warning.opacity(0.45),
        )
        .outline()
        .small()
        .child(
            div()
                .text_size(ui.px(11.))
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(state_label),
        ),
        ToolApprovalState::Pending => Tag::custom(p.elevated, p.muted_foreground, p.border)
            .outline()
            .small()
            .child(
                div()
                    .text_size(ui.px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .whitespace_nowrap()
                    .child(state_label),
            ),
        ToolApprovalState::Approved => {
            Tag::custom(p.success.opacity(0.14), p.success, p.success.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child(state_label),
                )
        }
        ToolApprovalState::Denied { .. } => {
            Tag::custom(p.danger.opacity(0.14), p.danger, p.danger.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child(state_label),
                )
        }
        ToolApprovalState::Cancelled { .. } => Tag::custom(
            p.warning_tint(0.14),
            p.warning_on_tint,
            p.warning.opacity(0.45),
        )
        .outline()
        .small()
        .child(
            div()
                .text_size(ui.px(11.))
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(state_label),
        ),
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
    // Only while a decision is open: the hints describe the tool as it is
    // advertised now, which says little about a call that already ran.
    // "Always allow" sends the same definition, so that the engine refuses a
    // grant for a tool that has changed since this card was drawn.
    let (tool_title, tool_hints, shown_definition) = if is_live_pending {
        view.read(cx)
            .state
            .mcp_tools
            .iter()
            .find(|tool| tool.server_id == server_id && tool.name == tool_name)
            .map(|tool| {
                (
                    tool.display_title().map(approval_args::visible_label),
                    tool.annotations
                        .as_ref()
                        .map(McpToolAnnotations::hints)
                        .unwrap_or_default(),
                    Some(tool.approval_binding()),
                )
            })
            .unwrap_or_default()
    } else {
        Default::default()
    };
    let is_destructive = tool_hints.contains(&McpToolHint::Destructive);
    let pending_accent = if is_destructive { p.danger } else { p.warning };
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
    let args_lines = &args_preview.lines;
    let show_copy = !args_preview.nesting_truncated;
    let server_label: SharedString = approval_args::visible_label(server_id).into();
    let tool_label: SharedString = approval_args::visible_label(tool_name).into();

    v_flex()
        .id(("mcp-card", row_ix * 16 + tc_idx))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(if is_live_pending {
            pending_accent.opacity(0.55)
        } else {
            p.border
        })
        .when(is_live_pending, |this| this.border_l_4())
        .overflow_hidden()
        .child(
            // Header strip (36px). In a narrow pane the state tag, and then the tool name, move to
            // their own line, so that the name stays readable next to the decision.
            h_flex()
                .min_h(ui.px(36.))
                .py(px(4.))
                .px(px(12.))
                .flex_wrap()
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap_x(px(6.))
                        .items_center()
                        .min_w_0()
                        .flex_wrap()
                        .child(Icon::new(IconName::SquareTerminal).small().text_color(
                            if is_live_pending {
                                pending_accent
                            } else {
                                p.muted_foreground
                            },
                        ))
                        .child(
                            div()
                                .id(("mcp-server-name", row_ix * 16 + tc_idx))
                                .a11y_static_text(server_label.clone())
                                .test_support()
                                .text_size(ui.px(12.))
                                .text_color(p.muted_foreground)
                                .truncate()
                                .tooltip(text_tooltip(server_label.clone()))
                                .child(server_label.clone()),
                        )
                        .child(
                            div()
                                .text_size(ui.px(12.))
                                .text_color(p.tertiary)
                                .child("/"),
                        )
                        .child({
                            let tool_name_id: gpui_kit::ElementId = if is_primary_pending {
                                "mcp-tool-name".into()
                            } else {
                                ("mcp-tool-name", row_ix * 16 + tc_idx).into()
                            };
                            let tool_name_child = if name_find_matches.is_empty() {
                                tool_label.clone().into_any_element()
                            } else {
                                let highlights = if tool_label == tool_name {
                                    build_in_chat_highlight_styles(
                                        &name_find_matches,
                                        active_find_ix,
                                        &tool_label,
                                        p,
                                    )
                                } else {
                                    let local: Vec<(usize, std::ops::Range<usize>)> =
                                        find_case_insensitive_ranges(&tool_label, &find_query)
                                            .into_iter()
                                            .enumerate()
                                            .collect();
                                    build_in_chat_highlight_styles(
                                        &local,
                                        usize::MAX,
                                        &tool_label,
                                        p,
                                    )
                                };
                                StyledText::new(tool_label.clone())
                                    .with_highlights(highlights)
                                    .into_any_element()
                            };
                            div()
                                .id(tool_name_id)
                                .test_support()
                                .a11y_static_text(tool_label.clone())
                                .text_size(ui.px(12.5))
                                .font_family(mono.clone())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .truncate()
                                .tooltip(text_tooltip(tool_label.clone()))
                                .child(tool_name_child)
                        }),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .flex_shrink_0()
                        .when(ran_auto_approved, |this| {
                            this.child(
                                div()
                                    .id(("mcp-auto-approved", row_ix * 16 + tc_idx))
                                    .test_support()
                                    .a11y_static_text("Auto-approved by an Always allow grant")
                                    .child(
                                        Tag::custom(p.elevated, p.muted_foreground, p.border)
                                            .outline()
                                            .small()
                                            .child(
                                                div()
                                                    .text_size(ui.px(11.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .whitespace_nowrap()
                                                    .child("auto-approved"),
                                            ),
                                    ),
                            )
                        })
                        // Hidden once the grant is gone: the chip describes this
                        // past call, the button acts on the current grant.
                        .when(ran_auto_approved && always_allow, |this| {
                            let view_stop_auto_approve = view.clone();
                            let server_id_stop = server_id.to_owned();
                            let tool_name_stop = tool_name.to_owned();
                            let stop_auto_approve_label =
                                format!("Stop auto-approving {server_label}/{tool_label}");
                            this.child(
                                Button::new(("mcp-stop-auto-approve", row_ix * 16 + tc_idx))
                                    .ghost()
                                    .xsmall()
                                    .label("Stop auto-approving")
                                    .accessibility_label(stop_auto_approve_label)
                                    .on_click(move |_, _, cx| {
                                        view_stop_auto_approve.update(cx, |this, cx| {
                                            this.revoke_tool_always_allow(
                                                &server_id_stop,
                                                &tool_name_stop,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                        })
                        .child(
                            div()
                                .id(("mcp-approval-state", row_ix * 16 + tc_idx))
                                .test_support()
                                .a11y_static_text(state_label)
                                .flex_shrink_0()
                                .child(state_tag),
                        ),
                ),
        )
        .when(tool_title.is_some() || !tool_hints.is_empty(), |this| {
            let hints_id: gpui_kit::ElementId = if is_primary_pending {
                "mcp-tool-hints".into()
            } else {
                ("mcp-tool-hints", row_ix * 16 + tc_idx).into()
            };
            this.child(
                div()
                    .w_full()
                    .px(px(12.))
                    .pt(px(8.))
                    .child(render_tool_hints(hints_id, tool_title, &tool_hints, p, ui)),
            )
        })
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
                        .text_size(ui.px(11.))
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
            // Only a waiting call will still be sent. After a denial this line would be wrong.
            if let Some(destination) = destination.filter(|_| is_live_pending) {
                let text: SharedString = format!(
                    "Sends this query to {}.",
                    approval_args::visible_label(destination)
                )
                .into();
                block = block.child(
                    div()
                        .id(("mcp-destination", row_ix * 16 + tc_idx))
                        .test_support()
                        .a11y_static_text(text.clone())
                        .w_full()
                        .min_w_0()
                        .text_size(ui.px(11.5))
                        .text_color(p.foreground)
                        .whitespace_normal()
                        .child(text),
                );
            }
            if let Some(reason) = suspended_grant.filter(|_| is_live_pending) {
                block = block.child(approval_note(
                    ("mcp-grant-suspended", row_ix * 16 + tc_idx),
                    reason,
                    p,
                    ui,
                    cx.theme().font_family.clone(),
                ));
            }
            if let Some(note) = hidden_label.clone() {
                block = block.child(approval_note(hidden_id, note, p, ui, mono.clone()));
            }
            block = block.child(render_syntax_json_box(
                args_lines,
                args_id,
                args_aria.into(),
                p,
                ui,
                mono.clone(),
            ));
            if let Some(note) = truncation_label.clone() {
                block = block.child(approval_note(truncated_id, note, p, ui, mono.clone()));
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
        .when(is_live_pending, |this| {
            let server_id_allow = server_id.to_owned();
            let tool_name_allow = tool_name.to_owned();
            this.child(
                h_flex()
                    .px(px(12.))
                    .pb(px(10.))
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .flex_wrap()
                    // The wrapper can shrink, which lets a long label wrap inside the card.
                    .child(
                        div().min_w_0().child(
                            Switch::new(("mcp-always-allow", row_ix * 16 + tc_idx))
                                .small()
                                .checked(always_allow || always_allow_staged)
                                .label(format!("Always allow {server_label}/{tool_label}"))
                                .on_change(move |checked, _, cx| {
                                    let srv = server_id_allow.clone();
                                    let tool = tool_name_allow.clone();
                                    view_allow.update(cx, |this, cx| {
                                        if *checked {
                                            this.stage_tool_always_allow(
                                                tc_id,
                                                shown_definition.clone(),
                                                cx,
                                            );
                                        } else {
                                            this.unstage_or_revoke_tool_always_allow(
                                                tc_id, &srv, &tool, cx,
                                            );
                                        }
                                    });
                                }),
                        ),
                    )
                    // Always present and equally wide with and without the text, so that the text
                    // can come and go without moving the buttons or changing the height of the
                    // row. If the row is too narrow for it, the row wraps in both cases.
                    .child(
                        div()
                            .id("mcp-shortcuts-off-note")
                            .test_support()
                            .flex_1()
                            .min_w(ui.px(if is_primary_pending {
                                SHORTCUTS_OFF_NOTE_MIN_WIDTH
                            } else {
                                0.
                            }))
                            .truncate()
                            .text_right()
                            .text_size(ui.px(11.))
                            .text_color(p.tertiary)
                            .when(draft_blocks_shortcuts, |this| {
                                this.a11y_static_text(SHORTCUTS_OFF_NOTE)
                                    .tooltip(text_tooltip(SHORTCUTS_OFF_NOTE))
                                    .child(SHORTCUTS_OFF_NOTE)
                            }),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .min_w_0()
                            .flex_wrap()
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
                                this.children(
                                    crate::actions::live_shortcut_label(
                                        cx,
                                        &crate::actions::DenyPendingTool,
                                    )
                                    .map(|key| {
                                        shortcut_chip(
                                            "mcp-deny-shortcut",
                                            compact_approval_chip_label(key),
                                            cx,
                                        )
                                    }),
                                )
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
                                this.children(
                                    crate::actions::live_shortcut_label(
                                        cx,
                                        &crate::actions::ApprovePendingTool,
                                    )
                                    .map(|key| {
                                        shortcut_chip(
                                            "mcp-approve-shortcut",
                                            compact_approval_chip_label(key),
                                            cx,
                                        )
                                    }),
                                )
                            }),
                    ),
            )
        })
        .when_some(output_row, |this, (output, out_toggle_focus)| {
            let duration_label: SharedString = output
                .duration_ms
                .map(|ms| SharedString::from(format!("Output · {ms}ms")))
                .unwrap_or_else(|| SharedString::new_static("Output"));
            let is_err = output.is_error;
            let expanded_preview = output.expanded_preview;
            let output_open = expanded_preview.is_some();
            let view_copy_output = view.clone();
            // Shown whether or not the text is expanded: for a screenshot tool,
            // the image is the result.
            let ToolCardImages {
                tiles: image_tiles,
                hidden: hidden_images,
            } = images;
            this.child(
                v_flex()
                    .px(px(12.))
                    .pb(px(10.))
                    .gap(px(6.))
                    .child(
                        div()
                            .id(("mcp-out-toggle", row_ix * 16 + tc_idx))
                            .role(AccessRole::Button)
                            .aria_expanded(output_open)
                            .test_support()
                            .aria_label(duration_label.clone())
                            .track_focus(out_toggle_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .cursor_pointer()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(gpui_kit::transparent_black())
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(ui.px(11.5))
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
                    .when(!image_tiles.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .w_full()
                                .flex_wrap()
                                .gap(px(8.))
                                .children(image_tiles),
                        )
                    })
                    .when(hidden_images > 0, |el| {
                        let note: SharedString =
                            format!("More images in this result, not shown: {hidden_images}")
                                .into();
                        el.child(
                            div()
                                .id(("mcp-out-hidden-images", row_ix * 16 + tc_idx))
                                .test_support()
                                .a11y_static_text(note.clone())
                                .text_size(ui.px(11.5))
                                .text_color(p.muted_foreground)
                                .child(note),
                        )
                    })
                    .when_some(expanded_preview, |el, preview| {
                        let truncation_note = preview.truncation_label();
                        let revealed_note = preview.revealed_label();
                        let differs_from_output = preview.differs_from_output;
                        let preview_text = preview.text;
                        let out_content = if output.find_matches.is_empty() {
                            preview_text.clone().into_any_element()
                        } else {
                            let highlights = if !differs_from_output {
                                build_in_chat_highlight_styles(
                                    &output.find_matches,
                                    active_find_ix,
                                    &preview_text,
                                    p,
                                )
                            } else {
                                let local: Vec<(usize, std::ops::Range<usize>)> =
                                    find_case_insensitive_ranges(&preview_text, &find_query)
                                        .into_iter()
                                        .enumerate()
                                        .collect();
                                build_in_chat_highlight_styles(&local, usize::MAX, &preview_text, p)
                            };
                            StyledText::new(preview_text.clone())
                                .with_highlights(highlights)
                                .into_any_element()
                        };
                        let out_box = div()
                            .id(("mcp-out-scroll", row_ix * 16 + tc_idx))
                            .test_support()
                            .a11y_static_text(preview_text)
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
                            .text_size(ui.px(11.5))
                            .font_family(mono.clone())
                            .text_color(if is_err { p.danger } else { p.muted_foreground })
                            .child(out_content);
                        el.when_some(revealed_note, |el, note| {
                            el.child(approval_note(
                                ("mcp-out-hidden-revealed", row_ix * 16 + tc_idx),
                                note,
                                p,
                                ui,
                                mono.clone(),
                            ))
                        })
                        .child(out_box)
                        .when(differs_from_output, |el| {
                            el.child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .children(truncation_note.map(|note| {
                                        approval_note(
                                            ("mcp-out-truncated", row_ix * 16 + tc_idx),
                                            note,
                                            p,
                                            ui,
                                            mono.clone(),
                                        )
                                    }))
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
    ui: UiFontScale,
    mono: SharedString,
) -> impl IntoElement {
    let text = text.into();
    div()
        .id(id)
        .a11y_static_text(text.clone())
        .test_support()
        .w_full()
        .min_w_0()
        .px(px(8.))
        .py(px(6.))
        .rounded(px(6.))
        .bg(p.warning_tint(0.12))
        .border_1()
        .border_color(p.warning.opacity(0.45))
        .text_size(ui.px(11.5))
        .font_family(mono)
        .text_color(p.warning_on_tint)
        .whitespace_normal()
        .child(text)
}

/// Summary shown above the first pending card when multiple calls await approval.
pub(super) struct PendingRoundHeaderData {
    pub(super) start_idx: usize,
    pub(super) pending_count: usize,
    pub(super) round_total: usize,
    pub(super) any_destructive: bool,
}

/// Renders the round header with batch `Approve all` and `Deny all` controls.
pub(super) fn render_pending_round_header(
    view: &Entity<ShaleRootView>,
    conv_id: ConversationId,
    msg_id: MessageId,
    row_ix: usize,
    header: &PendingRoundHeaderData,
    cx: &App,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let ui = UiFontScale::from_app(cx);
    let pending_count = header.pending_count;
    let round_total = header.round_total;
    let label = if pending_count == round_total {
        format!("Model wants to run {pending_count} tools")
    } else {
        format!("{pending_count} of {round_total} tools waiting for approval")
    };
    let accent = if header.any_destructive {
        p.danger
    } else {
        p.warning
    };
    let icon_color = if header.any_destructive {
        p.danger_on_tint
    } else {
        p.warning_on_tint
    };
    let bg = if header.any_destructive {
        p.danger.opacity(0.10)
    } else {
        p.warning_tint(0.10)
    };
    let view_deny = view.clone();
    let view_approve = view.clone();

    h_flex()
        .id(("mcp-round-header", row_ix))
        .role(AccessRole::Group)
        .aria_label(label.clone())
        .test_support()
        .w_full()
        .min_w_0()
        .px(px(12.))
        .py(px(8.))
        .gap(px(8.))
        .flex_wrap()
        .items_center()
        .justify_between()
        .rounded(px(8.))
        .bg(bg)
        .border_1()
        .border_color(accent.opacity(0.45))
        .child(
            h_flex()
                .min_w_0()
                .gap(px(8.))
                .items_center()
                .child(
                    Icon::new(if header.any_destructive {
                        IconName::TriangleAlert
                    } else {
                        IconName::SquareTerminal
                    })
                    .small()
                    .text_color(icon_color),
                )
                .child(
                    div()
                        .id(("mcp-round-header-label", row_ix))
                        .test_support()
                        .a11y_static_text(label.clone())
                        .min_w_0()
                        .text_size(ui.px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .whitespace_normal()
                        .child(label),
                ),
        )
        .child(
            h_flex()
                .gap(px(8.))
                .items_center()
                .flex_shrink_0()
                .child(
                    Button::new(("mcp-deny-all", row_ix))
                        .ghost()
                        .danger()
                        .small()
                        .label("Deny all")
                        .accessibility_label(format!("Deny all {pending_count} pending tool calls"))
                        .on_click(move |_, _, cx| {
                            view_deny.update(cx, |this, cx| {
                                this.deny_all_pending_tool_calls(
                                    conv_id,
                                    msg_id,
                                    "Denied by user".into(),
                                    cx,
                                );
                            });
                        }),
                )
                .child(
                    Button::new(("mcp-approve-all", row_ix))
                        .primary()
                        .small()
                        .label("Approve all")
                        .accessibility_label(format!(
                            "Approve all {pending_count} pending tool calls"
                        ))
                        .on_click(move |_, _, cx| {
                            view_approve.update(cx, |this, cx| {
                                this.approve_all_pending_tool_calls(conv_id, msg_id, cx);
                            });
                        }),
                ),
        )
}

/// Says why Shale asks about a call to a tool that is always allowed.
pub(super) fn suspended_grant_note(tc: &ToolCallRecord) -> Option<String> {
    let (last, others) = tc.grant_suspended_by.split_last()?;
    let mut sources = others
        .iter()
        .map(|origin| origin.label())
        .collect::<Vec<_>>()
        .join(", ");
    if !sources.is_empty() {
        sources.push_str(" and ");
    }
    sources.push_str(last.label());
    Some(format!(
        "You always allow this tool, but this chat holds text from {sources}. That text may have caused this call, so check it first. Approve runs only this call. Your permission stays."
    ))
}
