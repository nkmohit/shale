//! One message of the thread, with its reasoning, sources, branches and actions.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    App, ClipboardItem, Div, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    KeyDownEvent, ParentElement as _, SharedString, Styled as _, StyledText, Window, div,
    prelude::*, px,
};
use shale_core::{
    AppCommand, McpToolHint, MessageStatus, NotificationLevel, ProviderKind, RatedReply, Role,
    StopReason, ToolApprovalState, ToolCallId, ToolCallRecord, ToolImage,
};

use crate::error_presentation::{ErrorAction, ErrorContext, error_presentation};
use crate::i18n::Translate as _;
use crate::motion::render_streaming_caret;
use crate::state::{
    AppMode, InChatFindField, KnowledgeCitation, ModelPickerTarget, ModelSelection, PaidAction,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, count_label, format_number, format_usd,
    provider_dot_color, provider_short_badge, tabular_mono_features, text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::artifact_pane::compute_artifact_pane_effective_width;
use crate::views::generated_image::ImageOwner;
use crate::views::model_markdown::{describe_destination, follow_link, is_activation};
use crate::views::rating::{RatingFocus, render_rating_buttons, render_rating_note};
use crate::views::{
    ShaleRootView, approval_args, attachments, keyed_focus_handle, tool_images, tool_output_preview,
};

use super::find_bar::{
    HighlightedBodyProps, build_in_chat_highlight_styles, render_highlighted_message_body,
};
use super::markdown::{format_tokens_per_sec, friendly_model_name, render_sparkline};
use super::tool_cards::{
    PendingRoundHeaderData, ToolCallCardProps, render_pending_round_header, render_tool_call_card,
    suspended_grant_note,
};
use super::{estimate_thread_card_inner_width, render_ended_early_notice};

/// Element id range reserved per message row for its citations.
const CITATION_IDS_PER_ROW: usize = shale_core::KnowledgeCitation::MAX_INDEX + 1;

/// What a tool call card shows. Leaves out the arguments, the output and the provider state of
/// the [`shale_core::ToolCallRecord`], which can be hundreds of kilobytes, so that drawing a row
/// never copies them.
pub(super) struct ToolCardData<'a> {
    pub(super) id: ToolCallId,
    pub(super) server_id: &'a str,
    pub(super) tool_name: &'a str,
    /// Service that a web search sends the query to.
    pub(super) destination: Option<&'a str>,
    pub(super) approval: &'a ToolApprovalState,
    /// `true` while the owning assistant message is still pending or streaming.
    pub(super) message_in_progress: bool,
    /// Why Shale asks although the tool is always allowed.
    pub(super) suspended_grant: Option<String>,
    pub(super) args_preview: Arc<approval_args::ApprovalArgsPreview>,
    pub(super) output: Option<ToolCardOutput>,
    pub(super) is_primary_pending: bool,
    pub(super) always_allow: bool,
    pub(super) always_allow_staged: bool,
    pub(super) auto_approved: bool,
    pub(super) name_find_matches: Vec<(usize, Range<usize>)>,
    pub(super) find_query: SharedString,
    pub(super) active_find_ix: usize,
}

/// The part of a finished tool call that its card shows.
pub(super) struct ToolCardOutput {
    pub(super) is_error: bool,
    pub(super) duration_ms: Option<u64>,
    /// Bounded preview of the output, present while the output is expanded.
    pub(super) expanded_preview: Option<tool_output_preview::ToolOutputPreview>,
    pub(super) find_matches: Vec<(usize, Range<usize>)>,
}

/// The images of a finished tool call.
#[derive(Default)]
pub(super) struct ToolCardImages {
    pub(super) tiles: Vec<gpui_kit::AnyElement>,
    /// Number of further images, for which there is no tile.
    pub(super) hidden: usize,
}

struct ReasoningRowData {
    tok_hint: SharedString,
    open: bool,
    /// Empty while the disclosure is closed.
    pub(super) text: SharedString,
    find_matches: Vec<(usize, Range<usize>)>,
    active_find_ix: usize,
}

/// Returns `true` when `always_allow_tools` contains `"{server_id}::{tool_name}"` without
/// allocating a `String` for common key lengths (or when the set is empty).
fn has_always_allow_tool(
    allowed: &std::collections::HashSet<String>,
    server_id: &str,
    tool_name: &str,
) -> bool {
    if allowed.is_empty() {
        return false;
    }
    let sep = shale_core::mcp::SCOPED_TOOL_KEY_SEPARATOR;
    let total = server_id.len() + sep.len() + tool_name.len();
    if total <= 256 {
        let mut buf = [0u8; 256];
        let s = server_id.as_bytes();
        let p = sep.as_bytes();
        let t = tool_name.as_bytes();
        buf[..s.len()].copy_from_slice(s);
        buf[s.len()..s.len() + p.len()].copy_from_slice(p);
        buf[s.len() + p.len()..total].copy_from_slice(t);
        if let Ok(key) = std::str::from_utf8(&buf[..total]) {
            return allowed.contains(key);
        }
    }
    allowed.contains(&shale_core::mcp::scoped_tool_key(server_id, tool_name))
}

/// The images to show for each of `calls`, and how many more it has. Copies share the image data.
fn shown_tool_images(calls: &[ToolCallRecord]) -> Vec<(ToolCallId, Vec<ToolImage>, usize)> {
    let has_any_image = calls.iter().any(|call| {
        call.output
            .as_ref()
            .is_some_and(|out| out.images().next().is_some())
    });
    if !has_any_image {
        return Vec::new();
    }
    let counts: Vec<usize> = calls
        .iter()
        .map(|call| call.output.as_ref().map_or(0, |out| out.images().count()))
        .collect();
    calls
        .iter()
        .zip(tool_images::shown_image_counts(&counts))
        .zip(&counts)
        .map(|((call, shown), count)| {
            let images = call.output.iter().flat_map(|out| out.images());
            (
                call.id,
                images.take(shown).cloned().collect(),
                count - shown,
            )
        })
        .collect()
}

pub(super) fn render_message_row(
    view: &Entity<ShaleRootView>,
    ix: usize,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let row_group: SharedString = format!("msg-row-grp-{ix}").into();

    // Create the focus handles first: they need `&mut App`, and the row borrows its message
    // from the view until it is built. Nothing below this point may need `&mut App`.
    let (
        msg_id,
        is_user_msg,
        can_be_rated,
        has_only_thumbs,
        has_generated_images,
        has_reasoning,
        has_telemetry,
        citations,
        calls_with_output,
        call_images,
        attachment_strip,
    ) = {
        let root = view.read(cx);
        let state = &root.state;
        let Some(tree) = state.active_tree.as_ref() else {
            return div().into_any_element();
        };
        let Some(msg) = state
            .active_path_node(ix)
            .and_then(|node| tree.get(node.message_id))
        else {
            return div().into_any_element();
        };
        let is_user_msg = msg.role == Role::User;
        let can_be_rated = msg.can_be_rated();
        let has_only_thumbs = can_be_rated && tree.rating(msg.id).is_none();
        let has_generated_images = msg.role == Role::Assistant
            && msg
                .attachments
                .iter()
                .any(|att| att.kind == shale_core::AttachmentKind::Image);
        let citations = state.citations_for_message(msg);
        (
            msg.id,
            is_user_msg,
            can_be_rated,
            has_only_thumbs,
            has_generated_images,
            msg.reasoning.is_some(),
            msg.role == Role::Assistant && (msg.latency.is_some() || msg.usage.is_some()),
            if citations.is_empty() {
                Vec::new()
            } else {
                citations
                    .iter()
                    .map(|cite| (cite.index, cite.url.is_some()))
                    .collect::<Vec<_>>()
            },
            if msg.tool_calls.is_empty() {
                Vec::new()
            } else {
                msg.tool_calls
                    .iter()
                    .map(|call| call.output.is_some())
                    .collect::<Vec<_>>()
            },
            shown_tool_images(&msg.tool_calls),
            (is_user_msg && !msg.attachments.is_empty())
                .then(|| root.attachment_strip(msg.id, &msg.attachments))
                .flatten(),
        )
    };
    let (rating_prefix, rating_focus, rating_focused) = if can_be_rated {
        let prefix = format!("msg-rate-{ix}");
        let focus = RatingFocus::new(&prefix, window, cx);
        let focused = focus.is_focused(window);
        if has_only_thumbs {
            focus.leave_note_button(window, cx);
        }
        (Some(prefix), Some(focus), focused)
    } else {
        (None, None, false)
    };
    // The user-message header buttons are tab stops, so their hover-revealed group must also be
    // painted while either has focus. Otherwise keyboard focus lands on controls nobody can see.
    let user_focuses = is_user_msg.then(|| {
        let copy = keyed_focus_handle(("focus-user-msg-copy", ix), window, cx);
        let edit = keyed_focus_handle(("focus-user-msg-edit", ix), window, cx);
        let focused = copy.is_focused(window) || edit.is_focused(window);
        (copy, edit, focused)
    });
    let reasoning_focus =
        has_reasoning.then(|| keyed_focus_handle(("focus-reasoning-toggle", ix), window, cx));
    let telemetry_focus =
        has_telemetry.then(|| keyed_focus_handle(("focus-msg-telemetry", ix), window, cx));
    let sources_focus = (!citations.is_empty())
        .then(|| keyed_focus_handle(("focus-sources-toggle", ix), window, cx));
    // The pill of each citation, and the open/link control of its drawer row.
    let citation_focuses: Vec<(FocusHandle, FocusHandle)> = citations
        .into_iter()
        .enumerate()
        .map(|(c_ix, (cite_idx, has_url))| {
            let first_id = ix * CITATION_IDS_PER_ROW;
            let pill = keyed_focus_handle(("focus-citation-pill", first_id + cite_idx), window, cx);
            let action = if has_url {
                keyed_focus_handle(("focus-citation-link", first_id + c_ix), window, cx)
            } else {
                keyed_focus_handle(("focus-citation-open", first_id + c_ix), window, cx)
            };
            (pill, action)
        })
        .collect();
    // One entry per tool call, so that the index of a call is also the index of its handle.
    let output_focuses: Vec<Option<FocusHandle>> = calls_with_output
        .into_iter()
        .enumerate()
        .map(|(tc_idx, has_output)| {
            has_output
                .then(|| keyed_focus_handle(("focus-mcp-out-toggle", ix * 16 + tc_idx), window, cx))
        })
        .collect();
    // Both start a decode, so they need `&mut App` too.
    let tool_card_images: Vec<ToolCardImages> = call_images
        .into_iter()
        .map(|(tc_id, images, hidden)| ToolCardImages {
            tiles: images
                .iter()
                .enumerate()
                .map(|(image_ix, image)| {
                    tool_images::render_tool_image(view, (tc_id, image_ix), image, p, cx)
                        .into_any_element()
                })
                .collect(),
            hidden,
        })
        .collect();
    let attachments_el = attachment_strip.map(|strip| {
        attachments::render_attachment_strip(
            view,
            attachments::AttachmentStripProps {
                message_id: msg_id,
                row_ix: ix,
                strip,
                mono: &mono,
                p,
            },
            window,
            cx,
        )
    });
    let images_block = has_generated_images
        .then(|| {
            view.update(cx, |this, cx| {
                this.render_generated_images(ImageOwner::Message(msg_id), cx)
            })
        })
        .flatten();

    let cx: &App = cx;

    // Build the row while borrowing `&Message` directly from the active tree via
    // `ActivePathCache`, avoiding per-frame path rebuilds, sibling `Vec` allocations, and
    // clones of the `Message`, its tool calls (with their whole output), and its citations.
    let (
        conv_id,
        is_user,
        compact,
        highlighted,
        show_assistant_actions_row,
        header,
        body_el,
        error_banner,
        ended_early_notice,
        unsaved_banner,
        actions_row,
        reasoning_info,
        citations_info,
        has_tool_calls,
        tool_cards,
        awaiting_image,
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
        let is_image_reply = is_assistant
            && msg
                .provider_id
                .zip(msg.model_id.as_deref())
                .is_some_and(|(provider, model_id)| root.state.is_image_model(provider, model_id));
        // A picture cannot be continued: its model would draw the instruction.
        let can_continue = msg.status.can_continue() && !is_image_reply;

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

        let timestamp: Option<SharedString> = show_timestamps
            .then(|| SharedString::from(root.state.format_message_timestamp(msg.created_at)));

        // Header bar
        let role_glyph = if is_user {
            div()
                .size(ui.px(16.))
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
                .size(ui.px(16.))
                .rounded_md()
                .bg(dot.opacity(0.18))
                .border_1()
                .border_color(dot.opacity(0.45))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .text_size(ui.px(11.))
                .font_family(mono.clone())
                .font_weight(FontWeight::BOLD)
                // The brand colors are too light for text in light themes.
                .text_color(p.text_on_tint(dot, 0.18, p.background))
                .child(provider_short_badge(kind))
        };

        let role_name: SharedString = match msg.role {
            Role::User => SharedString::new_static("You"),
            Role::Assistant => msg
                .model_id
                .as_deref()
                .map(friendly_model_name)
                .unwrap_or_else(|| SharedString::new_static("Assistant")),
            Role::System => SharedString::new_static("System"),
            Role::Tool => SharedString::new_static("Tool"),
        };

        let provider_tag = msg.provider_id.map(|kind| {
            Tag::custom(p.elevated, p.muted_foreground, p.border)
                .outline()
                .small()
                .child(
                    div()
                        .text_size(ui.px(11.))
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
                .a11y_static_text("Stopped")
                .flex_shrink_0()
                .child(
                    Tag::custom(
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
                            .font_family(mono.clone())
                            .whitespace_nowrap()
                            .child("Stopped"),
                    ),
                )
        });

        let fallback_badge = msg.fallback_from_model.as_deref().map(|primary| {
            let tip = format!("Primary model {primary} failed; answered via fallback.");
            div()
                .id(SharedString::from(format!("msg-fallback-badge-{ix}")))
                .test_support()
                .a11y_static_text(format!("via fallback from {primary}"))
                .flex_shrink_0()
                .tooltip(text_tooltip(tip))
                .child(
                    Tag::custom(p.muted, p.muted_foreground, p.border)
                        .outline()
                        .small()
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .whitespace_nowrap()
                                .child("via fallback"),
                        ),
                )
        });

        // Assistant telemetry strip (tabular mono >= 11px Medium)
        let mut telemetry = h_flex().gap(px(6.)).items_center().min_w_0().flex_wrap();
        if is_assistant && is_streaming {
            let reduced_motion = root.is_reduced_motion(cx);
            // The samples come from earlier text replies. A picture has no speed.
            let sample_slice: &[f32] = if is_image_reply {
                &[]
            } else {
                &root.state.token_rate_samples
            };
            let current_tps = sample_slice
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
            let sparkline_samples = if !reduced_motion && !is_image_reply {
                sample_slice.to_vec()
            } else {
                Vec::new()
            };
            telemetry = telemetry.child(
                h_flex()
                    .id(SharedString::from(format!("streaming-tps-badge-{ix}")))
                    .test_support()
                    .a11y_static_text(if reduced_motion {
                        format!("Streaming rate {streaming_label} (reduced motion)")
                    } else {
                        format!("Streaming rate {streaming_label}")
                    })
                    .h(ui.px(20.))
                    .px(px(6.))
                    .gap(px(6.))
                    .rounded(px(5.))
                    .bg(p.primary.opacity(0.10))
                    .border_1()
                    .border_color(p.primary.opacity(0.28))
                    .items_center()
                    .flex_shrink_0()
                    .when(!reduced_motion, |this| {
                        this.child(render_sparkline(sparkline_samples, p.primary, ui))
                    })
                    .child(
                        div()
                            .text_size(ui.px(11.))
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.primary_on_tint)
                            .whitespace_nowrap()
                            .child(streaming_label),
                    ),
            );
            if let Some(&(round, max_rounds)) =
                root.state.tool_round_progress.get(&(conv_id, msg_id))
            {
                let round_label: SharedString = format!("Tool round {round}/{max_rounds}").into();
                telemetry = telemetry.child(
                    div()
                        .id(SharedString::from(format!("tool-round-badge-{ix}")))
                        .test_support()
                        .a11y_static_text(round_label.clone())
                        .h(ui.px(20.))
                        .px(px(6.))
                        .flex()
                        .items_center()
                        .rounded(px(5.))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.border)
                        .text_size(ui.px(11.))
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.muted_foreground)
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .child(round_label),
                );
            }
        } else if is_assistant {
            let mut parts: [Option<String>; 4] = [None, None, None, None];
            let mut part_count = 0usize;
            if let Some(lat) = msg.latency {
                parts[part_count] = Some(format!("{}ms", lat.ttft_ms));
                part_count += 1;
                if let Some(tps_label) = format_tokens_per_sec(lat.tokens_per_sec) {
                    parts[part_count] = Some(tps_label);
                    part_count += 1;
                }
            }
            if let Some(usage) = msg.usage {
                parts[part_count] = Some(format!("{} tok", format_number(usage.total_tokens())));
                part_count += 1;
                parts[part_count] = Some(
                    msg.estimated_cost_usd()
                        .map_or_else(|| "cost unknown".to_owned(), format_usd),
                );
                part_count += 1;
            }
            if part_count > 0 {
                let mut telemetry_text = String::new();
                for part in parts.iter().take(part_count).flatten() {
                    if !telemetry_text.is_empty() {
                        telemetry_text.push_str(" · ");
                    }
                    telemetry_text.push_str(part);
                }
                let last_part = part_count - 1;
                let view_inspect = view.clone();
                let view_inspect_key = view.clone();
                telemetry = telemetry.child(
                    h_flex()
                        .id(SharedString::from(format!("msg-telemetry-{ix}")))
                        .test_support()
                        .role(AccessRole::Button)
                        .aria_label(telemetry_text)
                        .when_some(telemetry_focus.as_ref(), |this, handle| {
                            this.track_focus(handle)
                        })
                        .tab_index(0)
                        .tab_stop(true)
                        .shale_focus_ring(p)
                        .cursor_pointer()
                        .tooltip(text_tooltip("Inspect message metrics in Inspector"))
                        .on_click(move |_, window, cx| {
                            view_inspect.update(cx, |this, cx| {
                                this.select_inspected_message(
                                    msg_id,
                                    crate::state::InspectorTab::Message,
                                    window,
                                    cx,
                                );
                            });
                        })
                        .on_key_down(move |event: &KeyDownEvent, window, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space")
                                && !event.keystroke.modifiers.modified()
                            {
                                view_inspect_key.update(cx, |this, cx| {
                                    this.select_inspected_message(
                                        msg_id,
                                        crate::state::InspectorTab::Message,
                                        window,
                                        cx,
                                    );
                                });
                                cx.stop_propagation();
                            }
                        })
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .hover(|s| s.text_color(p.foreground))
                        .whitespace_nowrap()
                        .min_w_0()
                        // One item per value, so that a narrow row breaks between values.
                        .flex_wrap()
                        .gap_x(ui.px(6.))
                        .children(parts.into_iter().take(part_count).enumerate().filter_map(
                            |(part_ix, part)| {
                                let mut part = part?;
                                if part_ix < last_part {
                                    part.push_str(" ·");
                                }
                                Some(
                                    div()
                                        .id(SharedString::from(format!(
                                            "msg-telemetry-{ix}-{part_ix}"
                                        )))
                                        .test_support()
                                        .flex_shrink_0()
                                        .child(part),
                                )
                            },
                        )),
                );
            }
        } else if let Some((user_copy_focus, user_edit_focus, user_action_focused)) = user_focuses {
            let view_copy = view.clone();
            let view_edit = view.clone();
            telemetry = telemetry.child(
                h_flex()
                    .id(SharedString::from(format!("user-header-actions-{ix}")))
                    .test_support()
                    .gap(px(2.))
                    .items_center()
                    .opacity(if user_action_focused { 1.0 } else { 0.0 })
                    .group_hover(row_group.clone(), |s| s.opacity(1.0))
                    .child(
                        Button::new(("msg-copy", ix))
                            .track_focus(&user_copy_focus)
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
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            text,
                                        ));
                                        this.state.copied_message_id = Some(msg_id);
                                        this.state.copied_plain_message_id = None;
                                        this.plain_copy_task = None;
                                        this.state.announce("Copied");
                                        cx.notify();
                                    }
                                });
                            }),
                    )
                    .child(
                        Button::new(("msg-edit-branch", ix))
                            .track_focus(&user_edit_focus)
                            .ghost()
                            .xsmall()
                            .icon(IconName::Undo2)
                            .label("Edit")
                            .tooltip("Edit & branch")
                            .on_click(move |_, window, cx| {
                                view_edit.update(cx, |this, cx| {
                                    this.start_edit_and_branch(msg_id, window, cx);
                                });
                            }),
                    ),
            );
        }

        if let Some(timestamp) = timestamp {
            telemetry = telemetry.child(
                div()
                    .id(SharedString::from(format!("msg-timestamp-{ix}")))
                    .test_support()
                    .a11y_static_text(timestamp.clone())
                    .text_size(ui.px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(timestamp),
            );
        }

        let header = h_flex()
            .min_h(ui.px(20.))
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .min_w_0()
            // Telemetry may not fit beside the model name in a narrow window. It then moves to its
            // own line instead of covering the name.
            .flex_wrap()
            .child(
                h_flex()
                    .gap_x_2()
                    .items_center()
                    .min_w_0()
                    .flex_wrap()
                    .child(role_glyph)
                    .child(
                        div()
                            .id(("msg-author", ix))
                            .a11y_static_text(role_name.clone())
                            .test_support()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .truncate()
                            .tooltip(text_tooltip(role_name.clone()))
                            .child(role_name),
                    )
                    .when_some(provider_tag, |this, tag| this.child(tag))
                    .when_some(stopped_badge, |this, badge| this.child(badge))
                    .when_some(fallback_badge, |this, badge| this.child(badge)),
            )
            .child(telemetry);

        // Body content: Markdown + native LaTeX Math display cards + native Mermaid vector diagrams,
        // or highlighted StyledText runs when In-Chat Find matches occurrences inside this message.
        let reduced_motion = root.is_reduced_motion(cx);
        let prose_size_px = root.state.prose_size_px;
        let line_height = root.state.line_height;
        let viewport_w: f32 = window.viewport_size().width.into();
        let show_artifact_pane = root.state.mode == AppMode::Chat && root.state.artifact_pane.open;
        let inspector_visible = root.state.mode == AppMode::Chat
            && !(show_artifact_pane
                && viewport_w < crate::state::ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH)
            && !root.effective_inspector_collapsed(window);
        let artifact_w = if show_artifact_pane {
            compute_artifact_pane_effective_width(
                viewport_w,
                root.state.sidebar_collapsed,
                inspector_visible,
                root.state.artifact_pane.width_px,
            )
        } else {
            0.0
        };
        let available_card_width = estimate_thread_card_inner_width(
            viewport_w,
            root.state.sidebar_collapsed,
            inspector_visible,
            artifact_w,
        );
        let raw_body_el = if content_find_matches.is_empty() {
            let shared_content: SharedString = if msg.content.is_empty() {
                SharedString::new_static("")
            } else {
                SharedString::from(root.state.message_content_shared(msg_id, &msg.content))
            };
            let managed_stream_state = root
                .streaming_text_view
                .as_ref()
                .filter(|m| {
                    m.conversation_id == conv_id
                        && m.message_id == msg_id
                        && is_assistant
                        && is_streaming
                        && m.synced_len == msg.content.len()
                })
                .map(|m| {
                    m.mounted_once.set(true);
                    m.state.clone()
                });
            crate::views::rich_blocks::render_rich_message_body(
                crate::views::rich_blocks::RichMessageBodyProps {
                    msg_id,
                    row_ix: ix,
                    content: shared_content,
                    is_assistant,
                    is_streaming,
                    reduced_motion,
                    workspace: Some(view.downgrade()),
                    managed_stream_state,
                    prose_size_px,
                    line_height,
                    available_width: Some(available_card_width),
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
                    available_width: Some(available_card_width),
                    p,
                },
                cx,
            )
        };
        let msg_artifacts = if is_assistant {
            root.state.message_artifacts_shared(msg)
        } else {
            Arc::from([])
        };
        let artifact_pills_el = (!msg_artifacts.is_empty()).then(|| {
            let mut pills = h_flex().w_full().flex_wrap().gap(px(6.)).pt(px(4.));
            for (pill_idx, art) in msg_artifacts.iter().enumerate() {
                let ws = view.downgrade();
                let artifacts = Arc::clone(&msg_artifacts);
                let art_lines = art.line_count;
                let pill_id: SharedString =
                    format!("artifact-pill-{}-{pill_idx}", msg_id.as_uuid()).into();
                let meta_tag = art.language.as_deref().unwrap_or("artifact").to_owned();
                pills = pills.child(
                    h_flex()
                        .id(pill_id)
                        .role(AccessRole::Button)
                        .aria_label(format!("Open artifact {}", art.title))
                        .test_support()
                        .tab_index(0)
                        .shale_focus_ring(p)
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
                            let art = &artifacts[pill_idx];
                            let info = art.language.clone().map(|l| {
                                if art.title.contains('.') {
                                    format!("{l}:{}", art.title)
                                } else {
                                    l
                                }
                            });
                            let _ = ws.update(cx, |this, cx| {
                                this.open_artifact_from_code_block(
                                    msg_id,
                                    info.clone(),
                                    art.content.clone(),
                                    window,
                                    cx,
                                );
                            });
                        })
                        .child(Icon::new(IconName::FileText).xsmall().text_color(p.primary))
                        .child(
                            div()
                                .text_size(ui.px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .child(art.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(ui.px(10.5))
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .child(format!("{meta_tag} · {art_lines}L")),
                        )
                        .child(
                            div()
                                .text_size(ui.px(10.5))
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
            MessageStatus::Error(err) => {
                let language = root.state.language;
                let error_provider = msg.provider_id.unwrap_or(root.state.active_provider);
                let model_label = msg.model_id.as_deref().map(friendly_model_name);
                let pres = error_presentation(ErrorContext {
                    raw_error: err,
                    stored_kind: msg.error_kind.as_ref(),
                    provider: error_provider,
                    model_label: model_label.as_deref(),
                    allow_compact: true,
                    allow_settings: true,
                    language,
                });
                let details_open = root.state.expanded_error_details.contains(&msg_id);
                let target_provider = pres.target_provider;
                let mut actions_row = h_flex().w_full().gap(ui.px(6.)).flex_wrap().items_center();
                for (action_ix, action) in pres.actions.iter().copied().enumerate() {
                    let btn_id = match action {
                        ErrorAction::OpenProviderSettings { .. } => ("msg-add-api-key", ix),
                        ErrorAction::SwitchModel => ("msg-switch-model", ix),
                        ErrorAction::Retry => ("msg-error-retry", ix),
                        ErrorAction::CompactBranch => ("msg-error-compact", ix),
                        ErrorAction::RescanLocalServers => ("msg-error-rescan", ix),
                    };
                    let mut btn = Button::new(btn_id).xsmall().label(action.label(language));
                    btn = if action_ix == 0 {
                        btn.outline()
                    } else {
                        btn.ghost()
                    };
                    let view_act = view.clone();
                    btn = btn.on_click(move |_, window, cx| {
                        view_act.update(cx, |this, cx| match action {
                            ErrorAction::OpenProviderSettings { .. } => {
                                this.open_provider_settings(None, target_provider, window, cx);
                            }
                            ErrorAction::SwitchModel => {
                                this.open_model_picker(ModelPickerTarget::ActiveChat, window, cx);
                            }
                            ErrorAction::Retry => {
                                this.regenerate_message(conv_id, msg_id, window, cx);
                            }
                            ErrorAction::CompactBranch => {
                                this.compact_active_branch(window, cx);
                            }
                            ErrorAction::RescanLocalServers => {
                                if !this.state.local_discovery_in_progress {
                                    this.state.local_discovery_in_progress = true;
                                    this.emit_command(AppCommand::DiscoverLocalRuntimes);
                                    cx.notify();
                                }
                            }
                        });
                    });
                    actions_row = actions_row.child(btn);
                }
                let has_actions = !pres.actions.is_empty();
                let has_details = pres.details.is_some();
                if has_details {
                    let view_toggle = view.clone();
                    actions_row = actions_row.child(
                        Button::new(("msg-error-details-toggle", ix))
                            .ghost()
                            .xsmall()
                            .icon(if details_open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label(if details_open {
                                language.t("err-details-hide")
                            } else {
                                language.t("err-details-show")
                            })
                            .on_click(move |_, _, cx| {
                                view_toggle.update(cx, |this, cx| {
                                    if !this.state.expanded_error_details.remove(&msg_id) {
                                        this.state.expanded_error_details.insert(msg_id);
                                    }
                                    this.scroller.update(cx, |s, cx| {
                                        s.remeasure_items(ix..ix + 1, cx);
                                    });
                                    cx.notify();
                                });
                            }),
                    );
                }
                Some(
                    v_flex()
                        .id(("message-error", ix))
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .bg(p.danger.opacity(0.10))
                        .border_1()
                        .border_color(p.danger.opacity(0.35))
                        .gap(px(8.))
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(8.))
                                .items_center()
                                .child(
                                    Icon::new(IconName::CircleAlert)
                                        .small()
                                        .flex_shrink_0()
                                        .text_color(p.danger),
                                )
                                .child(
                                    div()
                                        .id(("message-error-text", ix))
                                        .test_support()
                                        .a11y_static_text(pres.headline.clone())
                                        // Without this the item cannot shrink below its
                                        // unwrapped text, and the end of the error is cut off.
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(ui.px(12.5))
                                        .text_color(p.danger_on_tint)
                                        .child(pres.headline),
                                ),
                        )
                        .when(has_actions || has_details, |this| this.child(actions_row))
                        .when_some(pres.details.filter(|_| details_open), |this, details| {
                            this.child(
                                div()
                                    .id(("msg-error-details", ix))
                                    .test_support()
                                    .a11y_static_text(details.clone())
                                    .w_full()
                                    .min_w_0()
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(px(4.))
                                    .bg(p.background.opacity(0.55))
                                    .border_1()
                                    .border_color(p.danger.opacity(0.22))
                                    .font_family(mono.clone())
                                    .text_size(ui.px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child(details),
                            )
                        }),
                )
            }
            _ => None,
        };

        let ended_early_notice = match &msg.status {
            MessageStatus::EndedEarly(reason) => Some(render_ended_early_notice(
                SharedString::from(format!("msg-ended-early-{ix}")),
                reason,
                p,
                ui,
            )),
            _ => None,
        };

        // Stays until storage accepts the reply, because it would be lost with the app.
        let unsaved_banner = root.state.unsaved_reply_ids.contains(&msg_id).then(|| {
            let view_copy = view.clone();
            let text = "Not saved. This reply is only in memory; Shale keeps trying to save it.";
            h_flex()
                .id(("msg-unsaved", ix))
                .test_support()
                .a11y_static_text(text)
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
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(p.danger),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(ui.px(12.5))
                        .text_color(p.danger)
                        .child(text),
                )
                .when(!msg.content.is_empty(), |this| {
                    this.child(
                        Button::new(("msg-unsaved-copy", ix))
                            .ghost()
                            .xsmall()
                            .icon(if copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .label(if copied { "Copied" } else { "Copy reply" })
                            .on_click(move |_, _, cx| {
                                view_copy.update(cx, |this, cx| {
                                    this.copy_message_markdown(msg_id, cx);
                                });
                            }),
                    )
                })
        });

        // Action row: branch switcher `< 2/3 >` stays visible; secondary actions reveal on row hover
        // for older messages while remaining immediately visible on the latest or stopped assistant message.
        let always_show_secondary = is_assistant && (is_last || is_cancelled);

        // Set when a sibling of this row leads to a reply that is still generating. The approval
        // card lives on that branch, so say when the reply is waiting for one.
        let generating_sibling = root
            .state
            .generating_branch()
            .filter(|(row, _)| *row == ix)
            .map(|(_, reply)| {
                if reply
                    .tool_calls
                    .iter()
                    .any(|tc| tc.approval == ToolApprovalState::Pending)
                {
                    (
                        "approval needed",
                        "A reply on another branch is waiting for tool approval",
                    )
                } else {
                    (
                        "generating…",
                        "A reply is still generating on another branch",
                    )
                }
            });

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
                .h(ui.px(22.))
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
                        .on_click(move |_, window, cx| {
                            view_prev.update(cx, |this, cx| {
                                this.switch_branch(conv_id, msg_id, -1, window, cx);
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
                        .a11y_static_text(format!("{}/{}", sib_idx + 1, sib_total))
                        .px(px(4.))
                        .text_size(ui.px(11.))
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
                        .on_click(move |_, window, cx| {
                            view_next.update(cx, |this, cx| {
                                this.switch_branch(conv_id, msg_id, 1, window, cx);
                            });
                        }),
                )
                .when_some(generating_sibling, |this, (label, tooltip)| {
                    this.child(
                        div()
                            .id("branch-generating")
                            .test_support()
                            .a11y_static_text(label)
                            .px(px(4.))
                            .text_size(ui.px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.primary)
                            .whitespace_nowrap()
                            .tooltip(text_tooltip(tooltip))
                            .child(label),
                    )
                })
        });

        let rated_reply = RatedReply::Message {
            conversation_id: conv_id,
            message_id: msg_id,
        };
        let rating = tree.rating(msg_id);
        // Keep the actions of a rated reply visible, so that its rating can be seen.
        let show_rating = rating.is_some() || rating_focused;

        let mut secondary_left = h_flex().items_center().gap(px(4.)).flex_wrap();
        // A turn that failed before producing anything has nothing to copy or fork from.
        let failed_without_output = matches!(msg.status, MessageStatus::Error(_))
            && msg.content.trim().is_empty()
            && msg.tool_calls.is_empty();

        if !is_user && !failed_without_output {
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
                        view_copy.update(cx, |this, cx| {
                            this.copy_message_markdown(msg_id, cx);
                        });
                    }),
            );
        }

        if let (Some(prefix), Some(focus)) = (&rating_prefix, &rating_focus) {
            secondary_left = secondary_left.child(render_rating_buttons(
                view,
                prefix,
                rated_reply,
                rating,
                focus,
            ));
        }

        if is_assistant && !failed_without_output {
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
                        view_copy_plain.update(cx, |this, cx| {
                            this.copy_message_plain(msg_id, cx);
                        });
                    }),
            );
        }

        if is_assistant {
            if !msg.content.trim().is_empty() {
                let reading = root
                    .state
                    .read_aloud
                    .is_some_and(|reading| reading.message_id == msg_id);
                let view_read = view.clone();
                secondary_left = secondary_left.child(
                    Button::new(("msg-read-aloud", ix))
                        .ghost()
                        .xsmall()
                        .label(if reading {
                            "Stop reading"
                        } else {
                            "Read aloud"
                        })
                        .tooltip(if reading {
                            "Stop reading this message"
                        } else {
                            "Read this message aloud"
                        })
                        .on_click(move |_, _, cx| {
                            view_read.update(cx, |this, cx| {
                                this.toggle_read_aloud(msg_id, cx);
                            });
                        }),
                );
            }

            let view_regen = view.clone();
            secondary_left = secondary_left.child(
                Button::new(("msg-regen", ix))
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip("Regenerate response")
                    .on_click(move |_, window, cx| {
                        view_regen.update(cx, |this, cx| {
                            this.regenerate_message(conv_id, msg_id, window, cx);
                        });
                    }),
            );

            if !failed_without_output {
                let view_fork = view.clone();
                secondary_left = secondary_left.child(
                    Button::new(("msg-fork", ix))
                        .ghost()
                        .xsmall()
                        .icon(IconName::ExternalLink)
                        .label("Duplicate")
                        .tooltip("Duplicate chat from here")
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

            if !msg.status.is_in_progress() {
                let view_arena = view.clone();
                secondary_left = secondary_left.child(
                    Button::new(("msg-arena", ix))
                        .ghost()
                        .xsmall()
                        .icon(IconName::LayoutDashboard)
                        .label("Arena")
                        .accessibility_label("Arena from here")
                        .tooltip("Arena from here: compare models on the next turn")
                        .on_click(move |_, window, cx| {
                            view_arena.update(cx, |this, cx| {
                                this.open_arena_from(msg_id, window, cx);
                            });
                        }),
                );
            }

            {
                let view_inspect = view.clone();
                let is_inspected = root.state.is_inspected_message_pinned()
                    && root.state.effective_inspected_message_id() == Some(msg_id);
                secondary_left = secondary_left.child(
                    Button::new(("msg-inspect", ix))
                        .ghost()
                        .xsmall()
                        .when(is_inspected, |b| b.outline())
                        .icon(IconName::Info)
                        .label("Inspect")
                        .accessibility_label("Inspect message and request")
                        .tooltip("Inspect message metrics and redacted request")
                        .on_click(move |_, window, cx| {
                            view_inspect.update(cx, |this, cx| {
                                this.select_inspected_message(
                                    msg_id,
                                    crate::state::InspectorTab::Request,
                                    window,
                                    cx,
                                );
                            });
                        }),
                );
            }

            // Later messages answered the text as it stands, so only the last
            // reply can be extended in place.
            if is_last && can_continue {
                let (continue_label, continue_tooltip) = match &msg.status {
                    MessageStatus::EndedEarly(StopReason::ToolRoundLimit { .. }) => {
                        let extra = root.state.max_tool_rounds;
                        let label = if extra == 1 {
                            "Continue (1 more round)".to_owned()
                        } else {
                            format!("Continue ({extra} more rounds)")
                        };
                        (
                            label,
                            "Grant more tool rounds and continue without re-running completed tools",
                        )
                    }
                    _ => (
                        "Continue".to_owned(),
                        "Continue generating from where it stopped",
                    ),
                };
                let view_continue = view.clone();
                secondary_left = secondary_left.child(
                    Button::new(SharedString::from(format!("msg-continue-{ix}")))
                        .ghost()
                        .xsmall()
                        .label(continue_label)
                        .tooltip(continue_tooltip)
                        .on_click(move |_, window, cx| {
                            view_continue.update(cx, |this, cx| {
                                if this.refuse_missing_preset(cx) {
                                    return;
                                }
                                if this.state.hold_send_during_deletion() {
                                    this.ensure_toast_timer(cx);
                                    cx.notify();
                                    return;
                                }
                                let use_knowledge = this.state.uses_knowledge();
                                // The reply is continued with its own model.
                                let Some((provider, model_id)) = this
                                    .state
                                    .active_tree
                                    .as_ref()
                                    .and_then(|tree| tree.get(msg_id))
                                    .and_then(|m| m.provider_id.zip(m.model_id.clone()))
                                else {
                                    return;
                                };
                                let is_chat_model = this.state.active_provider == provider
                                    && this.state.active_model_id == model_id;
                                let model = ModelSelection {
                                    provider_id: this
                                        .state
                                        .active_provider_id
                                        .filter(|_| is_chat_model),
                                    provider,
                                    model_id,
                                };
                                let Ok(provider_id) = this.request_provider_for(&model, cx) else {
                                    return;
                                };
                                // A reply that is being written takes no rating.
                                this.save_rating_draft(cx);
                                this.close_rating_note(window, cx);
                                let command = AppCommand::ContinueReply {
                                    conversation_id: conv_id,
                                    assistant_message_id: msg_id,
                                    provider_id,
                                    params: this.state.model_params.clone(),
                                    use_knowledge,
                                    preset_id: this.state.active_preset_for_command(),
                                };
                                this.request_paid_command(
                                    PaidAction::Continue,
                                    conv_id,
                                    command,
                                    window,
                                    cx,
                                );
                            });
                        }),
                );
            }
        }

        let word_tok_badge = (is_assistant && !msg.content.trim().is_empty()).then(|| {
            let counts = root.state.message_text_counts(msg_id, &msg.content);
            let words = counts.words;
            let toks = msg
                .usage
                .map_or(counts.tokens, |u| u.output_tokens as usize);
            let label: SharedString = format!(
                "{} · {} tok",
                count_label(words as u64, "word", "words"),
                format_number(toks as u64),
            )
            .into();
            div()
                .id(SharedString::from(format!("msg-word-token-badge-{ix}")))
                .test_support()
                .a11y_static_text(label.clone())
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border_subtle)
                .text_size(ui.px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.tertiary)
                .whitespace_nowrap()
                .flex_shrink_0()
                .child(label)
        });

        let secondary_strip = h_flex()
            .id(SharedString::from(format!("msg-actions-hover-{ix}")))
            .flex_1()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .flex_wrap()
            .opacity(if always_show_secondary || show_rating {
                1.0
            } else {
                0.0
            })
            .group_hover(row_group.clone(), |s| s.opacity(1.0))
            .child(secondary_left)
            .when_some(word_tok_badge, |this, badge| this.child(badge));

        // For User turns, keep hover actions compact inline or below the bordered card so the card
        // itself stays tightly proportioned with symmetric vertical padding.
        let show_assistant_actions_row = !is_user || sib_total > 1;
        let actions_row = h_flex()
            .min_h(ui.px(24.))
            .w_full()
            .items_center()
            .gap(px(6.))
            .flex_wrap()
            .when_some(branch_switcher, |this, sw| this.child(sw))
            .child(secondary_strip);

        // Optional sub-blocks, borrowed because their text can be hundreds of KiB.
        let reasoning_info = msg.reasoning.as_ref().map(|reasoning| {
            let open = root.state.expanded_reasoning.contains(&msg_id);
            let tok_hint: SharedString = msg
                .usage
                .map(|u| u.reasoning_tokens)
                .filter(|&t| t > 0)
                .map(|t| SharedString::from(format!("Thought · {t} tok")))
                .unwrap_or_else(|| SharedString::new_static("Thought process"));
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
                    root.state
                        .message_reasoning_shared(msg_id, reasoning)
                        .into()
                } else {
                    SharedString::default()
                },
                find_matches,
                active_find_ix,
            }
        });

        let citations = root.state.citations_for_message(msg);
        let sources_open = root.state.expanded_sources.contains(&msg_id);
        let copy_paths: Vec<Option<String>> = if sources_open {
            citations
                .iter()
                .map(|cite| {
                    if cite.url.is_some() {
                        None
                    } else {
                        root.state
                            .knowledge_citation_copy_path(&cite.folder_id, &cite.path)
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let citations_info =
            (!citations.is_empty()).then_some((citations, sources_open, copy_paths));

        // Inline MCP Tool Approval Cards, rendered while `msg.tool_calls` stays borrowed.
        let has_tool_calls = !msg.tool_calls.is_empty();
        let mut tool_cards = v_flex().w_full().gap(px(10.));
        if has_tool_calls {
            let message_in_progress = msg.status.is_in_progress();
            let pending_round_header = if message_in_progress {
                let mut first_pending_idx = None;
                let mut pending_count = 0usize;
                let mut pending_round: Option<Option<u32>> = None;
                let mut same_round = true;
                for (tc_idx, tc) in msg.tool_calls.iter().enumerate() {
                    if tc.approval == ToolApprovalState::Pending {
                        if first_pending_idx.is_none() {
                            first_pending_idx = Some(tc_idx);
                            pending_round = Some(tc.round_index);
                        } else if pending_round != Some(tc.round_index) {
                            same_round = false;
                        }
                        pending_count += 1;
                    }
                }
                first_pending_idx
                    .filter(|_| pending_count >= 2)
                    .map(|start_idx| {
                        let round_total = match pending_round {
                            Some(Some(round)) if same_round => msg
                                .tool_calls
                                .iter()
                                .filter(|tc| tc.round_index == Some(round))
                                .count(),
                            _ => pending_count,
                        };
                        let any_destructive = root.state.mcp_tools.iter().any(|tool| {
                            tool.annotations
                                .as_ref()
                                .is_some_and(|a| a.hints().contains(&McpToolHint::Destructive))
                                && msg.tool_calls.iter().any(|tc| {
                                    tc.approval == ToolApprovalState::Pending
                                        && tc.server_id == tool.server_id
                                        && tc.tool_name == tool.name
                                })
                        });
                        PendingRoundHeaderData {
                            start_idx,
                            pending_count,
                            round_total,
                            any_destructive,
                        }
                    })
            } else {
                None
            };
            let find_query = if find_active {
                SharedString::from(root.state.in_chat_find_query.as_str())
            } else {
                SharedString::default()
            };
            let mut image_iter = tool_card_images.into_iter();
            for (tc_idx, tc) in msg.tool_calls.iter().enumerate() {
                if let Some(header) = pending_round_header
                    .as_ref()
                    .filter(|h| h.start_idx == tc_idx)
                {
                    tool_cards = tool_cards.child(render_pending_round_header(
                        view, conv_id, msg_id, ix, header, cx,
                    ));
                }
                let is_primary_pending = first_pending_call_id == Some(tc.id);
                let output_open = root.state.expanded_tool_outputs.contains(&tc.id);
                let allowed = has_always_allow_tool(
                    &root.state.always_allow_tools,
                    &tc.server_id,
                    &tc.tool_name,
                );
                let card = ToolCardData {
                    id: tc.id,
                    server_id: &tc.server_id,
                    tool_name: &tc.tool_name,
                    destination: tc.destination.as_deref(),
                    approval: &tc.approval,
                    message_in_progress,
                    suspended_grant: suspended_grant_note(tc),
                    args_preview: approval_args::cached_preview(
                        &root.approval_preview_cache,
                        tc.id,
                        &tc.arguments,
                        root.state.expanded_tool_args.contains(&tc.id),
                    ),
                    output: tc.output.as_ref().map(|output| ToolCardOutput {
                        is_error: output.is_error,
                        duration_ms: tc.duration_ms(),
                        expanded_preview: output_open.then(|| {
                            tool_output_preview::cached_preview(
                                &root.tool_output_preview_cache,
                                tc.id,
                                &output.content,
                            )
                        }),
                        find_matches: if output_open && find_active {
                            root.state.in_chat_find_matches_for_message(
                                msg_id,
                                InChatFindField::ToolOutput(tc.id),
                            )
                        } else {
                            Vec::new()
                        },
                    }),
                    is_primary_pending,
                    always_allow: allowed,
                    always_allow_staged: root.state.staged_always_allow.contains_key(&tc.id),
                    auto_approved: tc.auto_approved,
                    name_find_matches: if find_active {
                        root.state.in_chat_find_matches_for_message(
                            msg_id,
                            InChatFindField::ToolName(tc.id),
                        )
                    } else {
                        Vec::new()
                    },
                    find_query: find_query.clone(),
                    active_find_ix,
                };
                tool_cards = tool_cards.child(render_tool_call_card(
                    view,
                    ToolCallCardProps {
                        conv_id,
                        msg_id,
                        row_ix: ix,
                        tc_idx,
                        card,
                        images: image_iter.next().unwrap_or_default(),
                        out_toggle_focus: output_focuses[tc_idx].as_ref(),
                    },
                    cx,
                ));
            }
        }

        let awaiting_image = is_image_reply && is_streaming && msg.attachments.is_empty();

        (
            conv_id,
            is_user,
            compact,
            highlighted,
            show_assistant_actions_row,
            header,
            body_el,
            error_banner,
            ended_early_notice,
            unsaved_banner,
            actions_row,
            reasoning_info,
            citations_info,
            has_tool_calls,
            tool_cards,
            awaiting_image,
        )
    };

    // Optional collapsible reasoning disclosure
    let reasoning_row = reasoning_info.zip(reasoning_focus);
    let reasoning_block = reasoning_row.map(|(info, reasoning_focus)| {
        let view_toggle = view.clone();
        v_flex()
            .w_full()
            .gap(px(6.))
            .child(
                div()
                    .id(("reasoning-toggle", ix))
                    .role(AccessRole::Button)
                    .aria_expanded(info.open)
                    .test_support()
                    .aria_label(info.tok_hint.clone())
                    .track_focus(&reasoning_focus)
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
                    .text_color(p.muted_foreground)
                    .hover(|s| s.text_color(p.foreground))
                    .shale_focus_ring(p)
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
                        Icon::new(if info.open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall(),
                    )
                    .child(info.tok_hint),
            )
            .when(info.open, |this| {
                let reasoning_body = if info.find_matches.is_empty() {
                    div()
                        .id(("msg-reasoning-body", ix))
                        .a11y_static_text(info.text.clone())
                        .child(info.text)
                        .into_any_element()
                } else {
                    let highlights = build_in_chat_highlight_styles(
                        &info.find_matches,
                        info.active_find_ix,
                        &info.text,
                        p,
                    );
                    div()
                        .id(SharedString::from(format!(
                            "msg-reasoning-find-highlights-{ix}"
                        )))
                        .role(AccessRole::Label)
                        .aria_value(info.text.clone())
                        .test_support()
                        .aria_label(format!(
                            "{} highlighted",
                            count_label(
                                info.find_matches.len() as u64,
                                "reasoning match",
                                "reasoning matches",
                            )
                        ))
                        .child(StyledText::new(info.text).with_highlights(highlights))
                        .into_any_element()
                };
                this.child(
                    div()
                        .pl(px(12.))
                        .border_l_2()
                        .border_color(p.border)
                        .text_size(ui.px(12.5))
                        .line_height(ui.px(19.))
                        .text_color(p.muted_foreground)
                        .child(reasoning_body),
                )
            })
    });

    // Clickable `[1]` citation pills + collapsible `Sources (N)` drawer
    let sources_row = citations_info.zip(sources_focus);
    let sources_block =
        sources_row.map(|((citations, sources_open, copy_paths), sources_focus)| {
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
                    .role(AccessRole::Button)
                    .aria_expanded(sources_open)
                    .test_support()
                    .aria_label(format!("Sources ({count})"))
                    .track_focus(&sources_focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .h(ui.px(22.))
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
                    .shale_focus_ring(p)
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
                            .text_size(ui.px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(if sources_open {
                                p.primary_on_tint
                            } else {
                                p.foreground
                            })
                            .whitespace_nowrap()
                            .child(format!("Sources ({count})")),
                    ),
            );

            for (cite, (cite_focus, _)) in citations.iter().zip(&citation_focuses) {
                let cite_idx = cite.index;
                let mut cite_label = format!(
                    "Citation [{cite_idx}] {}, {}",
                    cite.location(),
                    cite.folder_name
                );
                if let Some(notice) = cite.status_notice() {
                    cite_label = format!("{cite_label}. {notice}");
                }
                let view_pill = view.clone();
                pill_row = pill_row.child(
                    div()
                        .id(if ix == 1 && cite_idx == 1 {
                            gpui_kit::ElementId::from("citation-pill-1")
                        } else {
                            ("citation-pill", ix * CITATION_IDS_PER_ROW + cite_idx).into()
                        })
                        .role(AccessRole::Button)
                        .test_support()
                        .aria_label(cite_label)
                        .track_focus(cite_focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .cursor_pointer()
                        .h(ui.px(20.))
                        .px(px(6.))
                        .rounded(px(4.))
                        .bg(p.primary.opacity(0.14))
                        .border_1()
                        .border_color(p.primary.opacity(0.35))
                        .hover(|s| s.border_color(p.primary.opacity(0.65)))
                        .shale_focus_ring(p)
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
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .text_color(p.primary_on_tint)
                                .child(format!("[{cite_idx}]")),
                        )
                        .child(
                            render_citation_location(cite)
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .max_w(ui.px(180.)),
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
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label("Cited sources")
                    .w_full()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .overflow_hidden();
                let rows = citations.iter().zip(&citation_focuses);
                for (c_ix, (cite, (_, action_focus))) in rows.enumerate() {
                    let row_key = ix * CITATION_IDS_PER_ROW + c_ix;
                    let location = cite.location();
                    let copy_path = copy_paths.get(c_ix).cloned().flatten();
                    let is_local = cite.url.is_none();

                    let header_row = if is_local {
                        let folder_id_open = cite.folder_id.clone();
                        let rel_open = cite.path.clone();
                        let open_line = cite.start_line;
                        let view_open = view.clone();

                        let folder_id_reveal = cite.folder_id.clone();
                        let rel_reveal = cite.path.clone();
                        let view_reveal = view.clone();

                        let open_tooltip = copy_path.as_deref().map_or_else(
                            || format!("Open {location}"),
                            |full| format!("Open {full}{}", cite.line_suffix()),
                        );
                        let copy_btn = copy_path.clone().map(|path_to_copy| {
                            let view_copy = view.clone();
                            Button::new(("citation-copy-path", row_key))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .tooltip("Copy path")
                                .accessibility_label(format!("Copy path for {location}"))
                                .on_click(move |_, _, cx| {
                                    copy_citation_path(&view_copy, &path_to_copy, cx);
                                })
                        });

                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                div()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.primary.opacity(0.14))
                                    .text_size(ui.px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.primary_on_tint)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child(format!("[{}]", cite.index)),
                            )
                            .child(
                                div()
                                    .id(("citation-open", row_key))
                                    .test_support()
                                    .role(AccessRole::Button)
                                    .aria_label(format!("Open {location}"))
                                    .tooltip(text_tooltip(open_tooltip))
                                    .track_focus(action_focus)
                                    .tab_index(0)
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .min_w_0()
                                    .flex_shrink(1.)
                                    .px(px(2.))
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .shale_focus_ring(p)
                                    .on_click(move |event, _, cx| {
                                        if !is_activation(event) || event.click_count() > 1 {
                                            return;
                                        }
                                        view_open.update(cx, |this, cx| {
                                            this.emit_command(AppCommand::OpenKnowledgeSource {
                                                folder_id: folder_id_open.clone(),
                                                relative_path: rel_open.clone(),
                                                line: open_line,
                                            });
                                            cx.notify();
                                        });
                                    })
                                    .child(
                                        render_citation_location(cite)
                                            .text_size(ui.px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(p.primary),
                                    ),
                            )
                            // Tells apart equal relative paths in different folders.
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(ui.px(11.))
                                    .text_color(p.muted_foreground)
                                    .truncate()
                                    .child(cite.folder_name.clone()),
                            )
                            .child(div().flex_1())
                            .child(
                                h_flex()
                                    .gap(px(2.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(("citation-reveal", row_key))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::FolderOpen)
                                            .tooltip("Reveal in folder")
                                            .accessibility_label(format!(
                                                "Reveal {location} in folder"
                                            ))
                                            .on_click(move |_, _, cx| {
                                                view_reveal.update(cx, |this, cx| {
                                                    this.emit_command(
                                                        AppCommand::RevealKnowledgeSource {
                                                            folder_id: folder_id_reveal.clone(),
                                                            relative_path: rel_reveal.clone(),
                                                        },
                                                    );
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .when_some(copy_btn, |this, btn| this.child(btn)),
                            )
                    } else {
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                div()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.primary.opacity(0.14))
                                    .text_size(ui.px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.primary_on_tint)
                                    .whitespace_nowrap()
                                    .child(format!("[{}]", cite.index)),
                            )
                            .child(
                                render_citation_location(cite)
                                    .text_size(ui.px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground),
                            )
                            // Tells apart equal relative paths in different folders.
                            .child(
                                div()
                                    .text_size(ui.px(11.))
                                    .text_color(p.muted_foreground)
                                    .truncate()
                                    .child(cite.folder_name.clone()),
                            )
                    };

                    let item_row = v_flex()
                        .id(("citation-row", row_key))
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(3.))
                        .when(c_ix > 0, |this| {
                            this.border_t_1().border_color(p.border_subtle)
                        })
                        .child(header_row)
                        .when_some(cite.status_notice(), |this, notice| {
                            this.child(
                                div()
                                    .id(("citation-status", row_key))
                                    .test_support()
                                    .a11y_static_text(notice)
                                    .text_size(ui.px(11.))
                                    .text_color(p.warning_on_tint)
                                    .child(notice),
                            )
                        })
                        .when_some(cite.url.clone(), |row, url| {
                            // Citation URLs come from search services and providers. The row
                            // cuts long ones, so the tooltip and the label show the real
                            // address too.
                            let destination = describe_destination(&url);
                            row.child(
                                div()
                                    .id(("citation-link", row_key))
                                    .test_support()
                                    .role(AccessRole::Link)
                                    .aria_label(format!("Open {destination}"))
                                    .tooltip(text_tooltip(destination.clone()))
                                    .track_focus(action_focus)
                                    .tab_index(0)
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(gpui_kit::transparent_black())
                                    .text_size(ui.px(11.5))
                                    .font_family(mono.clone())
                                    .text_color(p.primary)
                                    .truncate()
                                    .shale_focus_ring(p)
                                    .child(destination)
                                    .on_click(move |event, window, cx| {
                                        follow_link(&url, event, window, cx);
                                    }),
                            )
                        })
                        .child(
                            div()
                                .text_size(ui.px(12.))
                                .line_height(ui.px(17.))
                                .text_color(p.muted_foreground)
                                .child(cite.excerpt.clone()),
                        );

                    let item_el = if is_local {
                        let view_menu = view.downgrade();
                        let folder_id_menu = cite.folder_id.clone();
                        let rel_menu = cite.path.clone();
                        let line_menu = cite.start_line;
                        let copy_path_menu = copy_path;
                        item_row
                            .context_menu(move |menu, _, _| {
                                let view_open = view_menu.clone();
                                let folder_open = folder_id_menu.clone();
                                let rel_open = rel_menu.clone();
                                let view_reveal = view_menu.clone();
                                let folder_reveal = folder_id_menu.clone();
                                let rel_reveal = rel_menu.clone();
                                let menu = menu
                                    .item(
                                        PopupMenuItem::new("Open")
                                            .icon(IconName::ExternalLink)
                                            .on_click(move |_, _, cx| {
                                                let _ = view_open.update(cx, |this, cx| {
                                                    this.emit_command(
                                                        AppCommand::OpenKnowledgeSource {
                                                            folder_id: folder_open.clone(),
                                                            relative_path: rel_open.clone(),
                                                            line: line_menu,
                                                        },
                                                    );
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("Reveal in folder")
                                            .icon(IconName::FolderOpen)
                                            .on_click(move |_, _, cx| {
                                                let _ = view_reveal.update(cx, |this, cx| {
                                                    this.emit_command(
                                                        AppCommand::RevealKnowledgeSource {
                                                            folder_id: folder_reveal.clone(),
                                                            relative_path: rel_reveal.clone(),
                                                        },
                                                    );
                                                    cx.notify();
                                                });
                                            }),
                                    );
                                if let Some(path_to_copy) = copy_path_menu.clone() {
                                    let view_copy = view_menu.clone();
                                    menu.item(
                                        PopupMenuItem::new("Copy path")
                                            .icon(IconName::Copy)
                                            .on_click(move |_, _, cx| {
                                                if let Some(strong) = view_copy.upgrade() {
                                                    copy_citation_path(&strong, &path_to_copy, cx);
                                                }
                                            }),
                                    )
                                } else {
                                    menu
                                }
                            })
                            .into_any_element()
                    } else {
                        item_row.into_any_element()
                    };

                    list = list.child(item_el);
                }
                drawer = drawer.child(list);
            }
            drawer
        });

    let rated_reply = RatedReply::Message {
        conversation_id: conv_id,
        message_id: msg_id,
    };
    let rating_note = render_rating_note(view, view.read(cx), rated_reply);

    let row_gap = if compact { px(4.) } else { px(6.) };
    let inner = if is_user {
        v_flex()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .gap(row_gap)
            .child(header)
            .child(body_el)
            .when_some(attachments_el, |this, strip| this.child(strip))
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
            .when(awaiting_image, |this| {
                this.child(
                    div()
                        .text_size(ui.px(12.))
                        .text_color(p.muted_foreground)
                        .child("Generating image…"),
                )
            })
            .when_some(images_block, |this, images| this.child(images))
            .when_some(sources_block, |this, src| this.child(src))
            .when_some(error_banner, |this, err| this.child(err))
            .when_some(ended_early_notice, |this, notice| this.child(notice))
            .when_some(unsaved_banner, |this, unsaved| this.child(unsaved))
            .child(div().pt(px(2.)).child(actions_row))
            .when_some(rating_note, |this, note| this.child(note))
    };

    let user_py = if compact { px(6.) } else { px(8.) };
    let asst_py = if compact { px(8.) } else { px(10.) };
    let row_bg = if view.read(cx).state.pending_delete_message_id == Some(msg_id) {
        p.danger.opacity(0.12)
    } else if highlighted {
        p.primary.opacity(0.12)
    } else if is_user {
        p.surface
    } else {
        p.background
    };

    let trimmed_divider = if !is_user {
        view.read(cx)
            .state
            .context_trimmed_counts
            .get(&(conv_id, msg_id))
            .copied()
            .filter(|&count| count > 0)
            .map(|count| {
                let label = format!(
                    "{} not sent",
                    count_label(count as u64, "earlier message", "earlier messages")
                );
                h_flex()
                    .id(SharedString::from(format!("context-trimmed-divider-{ix}")))
                    .test_support()
                    .a11y_static_text(label.clone())
                    .w_full()
                    .max_w(px(760.))
                    .mx_auto()
                    .pb(px(6.))
                    .gap(px(8.))
                    .items_center()
                    .child(div().flex_1().h(px(1.)).bg(p.border_subtle))
                    .child(
                        div()
                            .text_size(ui.px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(label),
                    )
                    .child(div().flex_1().h(px(1.)).bg(p.border_subtle))
            })
    } else {
        None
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
        .when_some(trimmed_divider, |this, divider| this.child(divider))
        .child(inner)
        .context_menu({
            let view = view.downgrade();
            move |menu, _, cx| {
                let has_replies = view
                    .read_with(cx, |this, _| {
                        this.state
                            .active_tree
                            .as_ref()
                            .is_some_and(|tree| !tree.children_of(Some(msg_id)).is_empty())
                    })
                    .unwrap_or(false);
                let view_delete = view.clone();
                let view_inspect = view.clone();
                menu.item(
                    PopupMenuItem::new(if has_replies {
                        "Delete message and replies…"
                    } else {
                        "Delete message…"
                    })
                    .icon(IconName::Delete)
                    .danger()
                    .on_click(move |_, _, cx| {
                        let _ = view_delete.update(cx, |this, cx| {
                            this.state.pending_delete_message_id = Some(msg_id);
                            cx.notify();
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new("Inspect message")
                        .icon(IconName::Info)
                        .on_click(move |_, window, cx| {
                            let target_tab = if is_user {
                                crate::state::InspectorTab::Message
                            } else {
                                crate::state::InspectorTab::Request
                            };
                            let _ = view_inspect.update(cx, |this, cx| {
                                this.select_inspected_message(msg_id, target_tab, window, cx);
                            });
                        }),
                )
            }
        })
        .into_any_element()
}

/// Path and line range of a citation. When space is short, the path loses its start, so
/// the file name and the whole line range stay visible.
fn render_citation_location(cite: &KnowledgeCitation) -> Div {
    h_flex()
        .min_w_0()
        .whitespace_nowrap()
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .map(|path| {
                    // A page title reads from its start, a file path from its end.
                    if cite.url.is_some() {
                        path.text_ellipsis()
                    } else {
                        path.text_ellipsis_start()
                    }
                })
                .child(cite.path.clone()),
        )
        .child(
            div()
                .id(("citation-lines", cite.index))
                .test_support()
                .flex_shrink_0()
                .child(cite.line_suffix()),
        )
}

fn copy_citation_path(view: &Entity<ShaleRootView>, path: &str, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(path.to_owned()));
    view.update(cx, |this, cx| {
        this.state
            .push_notification(NotificationLevel::Success, "Copied path", path.to_owned());
        cx.notify();
    });
}
