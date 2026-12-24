//! Virtualized flat chat thread using `MessageScroller`, streaming Markdown, sparkline, citations, and MCP cards.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::ScrollableMask;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextViewStyle;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    App, Axis, ClipboardItem, Context, Display, Div, ElementId, Entity, FocusHandle, FontWeight,
    HighlightStyle, Hsla, InteractiveElement as _, IntoElement, Overflow, ParentElement as _,
    PathBuilder, ScrollHandle, SharedString, StyleRefinement, Styled as _, StyledText, Window,
    canvas, div, point, prelude::*, px,
};
use shale_core::markdown::{
    ListTextDedenter, MarkdownBlock, MarkdownBlockKind, RichBlock, escape_math_fences,
};
use shale_core::{
    AppCommand, ConversationId, McpToolAnnotations, McpToolHint, MessageId, MessageStatus,
    ProviderKind, RatedReply, Role, StopReason, ToolApprovalState, ToolCallId, ToolCallRecord,
    ToolImage,
};

use crate::fallback::is_missing_key_error;
use crate::motion::{
    INSPECTOR_EXPANDED_WIDTH, SIDEBAR_COLLAPSED_WIDTH, SIDEBAR_EXPANDED_WIDTH,
    render_streaming_caret,
};
use crate::plain_text::try_strip_markdown_plain;
use crate::state::{
    AppMode, InChatFindField, KnowledgeCitation, ModelPickerTarget, ModelSelection, PaidAction,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, format_number, format_usd, kbd_chip,
    platform_shortcut, popover_shadow, provider_dot_color, provider_short_badge,
    tabular_mono_features, text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::artifact_pane::compute_artifact_pane_effective_width;
use crate::views::generated_image::ImageOwner;
use crate::views::model_markdown::{describe_destination, follow_link, model_markdown};
use crate::views::rating::{RatingFocus, render_rating_buttons, render_rating_note};
use crate::views::rich_blocks::{split_message_blocks, uuid_element_key};
use crate::views::{
    MIN_POINTER_TARGET, ShaleRootView, approval_args, attachments, keyed_focus_handle, tool_images,
    tool_output_preview,
};

/// Element id range reserved per message row for its citations.
const CITATION_IDS_PER_ROW: usize = shale_core::KnowledgeCitation::MAX_INDEX + 1;

/// Longest reply that "Copy plain" converts on the UI thread. `gpui-kit` uses the same limit
/// for the Markdown that it parses there.
const MAX_IMMEDIATE_PLAIN_COPY_BYTES: usize = 4 * 1024;

/// Warning banner naming why the provider ended a reply early.
pub(crate) fn render_ended_early_notice(
    id: SharedString,
    reason: &StopReason,
    p: ShalePalette,
    ui: UiFontScale,
) -> impl IntoElement + use<> {
    let notice = SharedString::from(reason.notice().into_owned());
    h_flex()
        .id(id)
        .test_support()
        .a11y_static_text(notice.clone())
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(p.warning.opacity(0.10))
        .border_1()
        .border_color(p.warning.opacity(0.35))
        .gap(px(8.))
        .items_center()
        .child(
            Icon::new(IconName::TriangleAlert)
                .small()
                .text_color(p.warning),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(ui.px(12.5))
                .text_color(p.foreground)
                .child(notice),
        )
}

/// Estimates the inner width available to full-width Mermaid cards inside
/// the active chat thread column, accounting for the sidebar, inspector, artifact pane,
/// row horizontal padding (`px_4`), the `760px` thread column cap, and the card border.
#[must_use]
pub(crate) fn estimate_thread_card_inner_width(
    viewport_w: f32,
    sidebar_collapsed: bool,
    inspector_visible: bool,
    artifact_pane_width: f32,
) -> f32 {
    let sidebar_w = if sidebar_collapsed {
        SIDEBAR_COLLAPSED_WIDTH
    } else {
        SIDEBAR_EXPANDED_WIDTH
    };
    let inspector_w = if inspector_visible {
        INSPECTOR_EXPANDED_WIDTH
    } else {
        0.0
    };
    let thread_pane_w = (viewport_w - sidebar_w - inspector_w - artifact_pane_width).max(200.0);
    let row_inner_w = (thread_pane_w - 32.0).min(760.0);
    (row_inner_w - 2.0).max(180.0)
}

impl ShaleRootView {
    /// Copies a reply without its Markdown syntax. A long reply is converted in the background,
    /// and reaches the clipboard when that is done.
    fn copy_message_plain(&mut self, msg_id: MessageId, cx: &mut Context<Self>) {
        let Some(message) = self.state.active_tree.as_ref().and_then(|t| t.get(msg_id)) else {
            return;
        };
        let content = message.content.clone();
        if content.len() <= MAX_IMMEDIATE_PLAIN_COPY_BYTES {
            let plain = try_strip_markdown_plain(&content);
            self.finish_plain_copy(msg_id, &content, plain, cx);
            return;
        }
        let converted = cx.background_spawn(async move {
            let plain = try_strip_markdown_plain(&content);
            (content, plain)
        });
        self.plain_copy_task = Some(cx.spawn(async move |this, cx| {
            let (content, plain) = converted.await;
            // The window may have closed in the meantime.
            let _ = this.update(cx, |this, cx| {
                this.finish_plain_copy(msg_id, &content, plain, cx);
            });
        }));
    }

    /// Puts the converted reply on the clipboard, or its Markdown if `plain` is `None`.
    fn finish_plain_copy(
        &mut self,
        msg_id: MessageId,
        content: &str,
        plain: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.plain_copy_task = None;
        self.state.set_plain_copy_result(msg_id, plain.is_some());
        self.state.announce("Copied plain");
        let text = plain.unwrap_or_else(|| content.trim().to_owned());
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        cx.notify();
    }

    fn copy_message_markdown(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        if let Some(message) = self
            .state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
        {
            cx.write_to_clipboard(ClipboardItem::new_string(message.content.clone()));
            self.state.copied_message_id = Some(message_id);
            self.state.copied_plain_message_id = None;
            self.plain_copy_task = None;
            self.state.announce("Copied");
            cx.notify();
        }
    }

    /// Measures every message again after the zoom changed, and keeps the reader at the same
    /// place inside the message at the top of the view.
    ///
    /// Runs before the list is laid out and compares against the applied zoom, so it covers every
    /// way the zoom can change, including a change made in another window.
    pub(crate) fn sync_message_list_zoom(&mut self, cx: &mut Context<Self>) {
        let ui = UiFontScale::from_app(cx);
        if self.measured_message_zoom != ui {
            self.measured_message_zoom = ui;
            self.scroller.update(cx, |s, cx| s.remeasure(cx));
        }
    }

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
        // `list_example` uses a short list inset; rows carry their own padding.
        let list_style = StyleRefinement::default().pt(px(4.)).pb(px(4.));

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

        let (composer, floating) = self.render_composer(window, cx);
        v_flex()
            .on_children_prepainted(self.fit_composer_to_column())
            .id("shale-thread-pane")
            .role(AccessRole::Region)
            .test_support()
            .aria_label("Chat thread")
            .track_focus(&self.thread_focus)
            .shale_focus_ring_shadow_only(p)
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| {
                style
                    .bg(p.primary.opacity(0.05))
                    .border_2()
                    .border_color(p.primary.opacity(0.65))
            })
            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _, cx| {
                this.handle_dropped_paths(paths.paths().to_vec(), cx);
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // A question must not hide the chat it is about.
                    .when(self.has_elicitation_card(), |this| this.min_h(px(48.)))
                    .w_full()
                    .overflow_hidden()
                    .child(scroller)
                    .when_some(self.latency_probe.as_ref(), |this, probe| {
                        let probe = probe.clone_handle();
                        this.child(
                            div().absolute().inset_0().child(
                                canvas(
                                    move |bounds, _, _| {
                                        probe.record_thread_viewport_bounds(bounds);
                                    },
                                    |_, _, _, _| {},
                                )
                                .size_full(),
                            ),
                        )
                    })
                    .when(self.state.in_chat_find_open, |this| {
                        this.child(self.render_in_chat_find_bar(window, cx))
                    })
                    .children(floating),
            )
            .children(self.render_elicitation_card(cx))
            .child(composer)
            .into_any_element()
    }

    fn render_in_chat_find_bar(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let ui = UiFontScale::from_app(cx);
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

        let bar = h_flex()
            .id("shale-in-chat-find")
            .role(AccessRole::Search)
            .test_support()
            .aria_label("In-chat find bar")
            .max_w_full()
            .min_h(ui.px(36.))
            .py(px(4.))
            .px(px(10.))
            // In a narrow pane the query field shrinks. Enlarged controls would leave too little
            // of it, so they move to a second line instead.
            .when(ui.factor() > 1.0, |this| this.flex_wrap())
            .gap(px(6.))
            .rounded(px(8.))
            .bg(p.popover)
            .border_1()
            .border_color(p.border)
            .shadow(popover_shadow(p))
            .items_center()
            .child(
                h_flex()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        Icon::new(IconName::Search)
                            .xsmall()
                            .flex_shrink_0()
                            .text_color(p.muted_foreground),
                    )
                    .child(
                        div()
                            .id("in-chat-find-field")
                            .test_support()
                            .w(ui.px(188.))
                            .min_w_0()
                            .child(
                                Input::new(self.in_chat_find_input())
                                    .id("in-chat-find-input")
                                    .appearance(false)
                                    .small()
                                    .aria_label("Find in conversation"),
                            ),
                    ),
            );
        let controls = h_flex()
            .ml_auto()
            .flex_shrink_0()
            .gap(px(6.))
            .when(!counter_label.is_empty(), |this| {
                this.child(
                    div()
                        .id("in-chat-find-counter")
                        .test_support()
                        .a11y_static_text(counter_label.clone())
                        .px(px(4.))
                        .text_size(ui.px(11.))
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
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(IconName::ChevronUp)
                    .disabled(total == 0)
                    .accessibility_label("Previous match")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.in_chat_find_prev(cx);
                        let find_input = this.ensure_in_chat_find_input(window, cx);
                        find_input.update(cx, |input, cx| input.focus(window, cx));
                    })),
            )
            .child(
                Button::new("in-chat-find-next")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(IconName::ChevronDown)
                    .disabled(total == 0)
                    .accessibility_label("Next match")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.in_chat_find_next(cx);
                        let find_input = this.ensure_in_chat_find_input(window, cx);
                        find_input.update(cx, |input, cx| input.focus(window, cx));
                    })),
            )
            .child(
                Button::new("in-chat-find-close")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(IconName::Close)
                    .accessibility_label("Close find bar")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_in_chat_find(window, cx);
                    })),
            );

        // Bounds the bar on both sides, so that it never grows past the edge of the pane.
        h_flex()
            .absolute()
            .top(px(12.))
            .left(px(20.))
            .right(px(20.))
            .justify_end()
            .child(bar.child(controls))
    }
}

/// What a tool call card shows. Leaves out the arguments, the output and the provider state of
/// the [`shale_core::ToolCallRecord`], which can be hundreds of kilobytes, so that drawing a row
/// never copies them.
struct ToolCardData {
    id: ToolCallId,
    server_id: String,
    tool_name: String,
    scoped_key: String,
    /// Service that a web search sends the query to.
    destination: Option<String>,
    approval: ToolApprovalState,
    /// Why Shale asks although the tool is always allowed.
    suspended_grant: Option<String>,
    args_preview: approval_args::ApprovalArgsPreview,
    output: Option<ToolCardOutput>,
    is_primary_pending: bool,
    always_allow: bool,
    auto_approved: bool,
}

/// The part of a finished tool call that its card shows.
struct ToolCardOutput {
    is_error: bool,
    duration_ms: Option<u64>,
    /// Bounded preview of the output, present while the output is expanded.
    expanded_preview: Option<tool_output_preview::ToolOutputPreview>,
}

/// The images of a finished tool call.
struct ToolCardImages {
    tiles: Vec<gpui_kit::AnyElement>,
    /// Number of further images, for which there is no tile.
    hidden: usize,
}

struct ReasoningRowData {
    tok_hint: String,
    open: bool,
    /// Empty while the disclosure is closed.
    text: SharedString,
    find_matches: Vec<(usize, Range<usize>)>,
    active_find_ix: usize,
}

/// The images to show for each of `calls`, and how many more it has. Copies share the image data.
fn shown_tool_images(calls: &[ToolCallRecord]) -> Vec<(ToolCallId, Vec<ToolImage>, usize)> {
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

fn render_message_row(
    view: &Entity<ShaleRootView>,
    ix: usize,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let row_group: SharedString = format!("msg-row-grp-{ix}").into();
    let rating_prefix = format!("msg-rate-{ix}");
    let rating_focus = RatingFocus::new(&rating_prefix, window, cx);
    let rating_focused = rating_focus.is_focused(window);

    // The user-message header buttons are tab stops, so their hover-revealed group must also be
    // painted while either has focus. Otherwise keyboard focus lands on controls nobody can see.
    // The handles are created here because `view` stays borrowed from `cx` below.
    let user_copy_focus = keyed_focus_handle(("focus-user-msg-copy", ix), window, cx);
    let user_edit_focus = keyed_focus_handle(("focus-user-msg-edit", ix), window, cx);
    let user_action_focused =
        user_copy_focus.is_focused(window) || user_edit_focus.is_focused(window);

    // Create the focus handles first: they need `&mut App`, and the row borrows its message
    // from the view until it is built. Nothing below this point may need `&mut App`.
    let (msg_id, has_reasoning, citations, calls_with_output, call_images, attachment_strip) = {
        let root = view.read(cx);
        let state = &root.state;
        let Some(msg) = state
            .active_path_node(ix)
            .and_then(|node| state.active_tree.as_ref()?.get(node.message_id))
        else {
            return div().into_any_element();
        };
        (
            msg.id,
            msg.reasoning.is_some(),
            state
                .citations_for_message(msg)
                .iter()
                .map(|cite| (cite.index, cite.url.is_some()))
                .collect::<Vec<_>>(),
            msg.tool_calls
                .iter()
                .map(|call| call.output.is_some())
                .collect::<Vec<_>>(),
            shown_tool_images(&msg.tool_calls),
            (msg.role == Role::User)
                .then(|| root.attachment_strip(msg.id, &msg.attachments))
                .flatten(),
        )
    };
    let reasoning_focus =
        has_reasoning.then(|| keyed_focus_handle(("focus-reasoning-toggle", ix), window, cx));
    let sources_focus = (!citations.is_empty())
        .then(|| keyed_focus_handle(("focus-sources-toggle", ix), window, cx));
    // The pill of each citation, and the link of each one that has a page.
    let citation_focuses: Vec<(FocusHandle, Option<FocusHandle>)> = citations
        .into_iter()
        .enumerate()
        .map(|(c_ix, (cite_idx, has_url))| {
            let first_id = ix * CITATION_IDS_PER_ROW;
            let pill = keyed_focus_handle(("focus-citation-pill", first_id + cite_idx), window, cx);
            let link = has_url
                .then(|| keyed_focus_handle(("focus-citation-link", first_id + c_ix), window, cx));
            (pill, link)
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
        attachments::render_attachment_strip(view, msg_id, ix, strip, &mono, p, window, cx)
    });
    let images_block = view.update(cx, |this, cx| {
        this.render_generated_images(ImageOwner::Message(msg_id), cx)
    });
    // Rows without thumbs, such as a reply that is still being written, have no control that
    // could take the focus.
    let has_only_thumbs = view
        .read(cx)
        .state
        .active_tree
        .as_ref()
        .is_some_and(|tree| {
            tree.rating(msg_id).is_none() && tree.get(msg_id).is_some_and(|msg| msg.can_be_rated())
        });
    if has_only_thumbs {
        rating_focus.leave_note_button(window, cx);
    }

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
        tool_cards_data,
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

        let timestamp =
            show_timestamps.then(|| root.state.format_message_timestamp(msg.created_at));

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

        // Assistant telemetry strip (tabular mono >= 11px Medium)
        let mut telemetry = h_flex().gap(px(6.)).items_center().min_w_0().flex_wrap();
        if is_assistant && is_streaming {
            let reduced_motion = root.is_reduced_motion(cx);
            // The samples come from earlier text replies. A picture has no speed.
            let sparkline_samples = if is_image_reply {
                Vec::new()
            } else {
                root.state.token_rate_samples.clone()
            };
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
                parts.push(
                    msg.estimated_cost_usd()
                        .map_or_else(|| "cost unknown".to_owned(), format_usd),
                );
            }
            if !parts.is_empty() {
                let telemetry_text = parts.join(" · ");
                let last_part = parts.len() - 1;
                telemetry = telemetry.child(
                    h_flex()
                        .id(SharedString::from(format!("msg-telemetry-{ix}")))
                        .test_support()
                        .a11y_static_text(telemetry_text)
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .min_w_0()
                        // One item per value, so that a narrow row breaks between values.
                        .flex_wrap()
                        .gap_x(ui.px(6.))
                        .children(parts.into_iter().enumerate().map(|(part_ix, part)| {
                            div()
                                .id(SharedString::from(format!("msg-telemetry-{ix}-{part_ix}")))
                                .test_support()
                                .flex_shrink_0()
                                .child(if part_ix < last_part {
                                    format!("{part} ·")
                                } else {
                                    part
                                })
                        })),
                );
            }
        } else if is_user {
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
                    .when_some(stopped_badge, |this, badge| this.child(badge)),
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
            crate::views::rich_blocks::render_rich_message_body(
                msg_id,
                ix,
                shared_content,
                is_assistant,
                is_streaming,
                reduced_motion,
                Some(view.downgrade()),
                prose_size_px,
                line_height,
                Some(available_card_width),
                p,
                cx,
            )
        } else {
            render_highlighted_message_body(
                msg_id,
                ix,
                &msg.content,
                &content_find_matches,
                active_find_ix,
                is_assistant,
                is_streaming,
                reduced_motion,
                prose_size_px,
                line_height,
                Some(available_card_width),
                p,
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
            MessageStatus::Error(err) => Some(
                v_flex()
                    .id(("message-error", ix))
                    .test_support()
                    .w_full()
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
                            .gap(px(8.))
                            .items_center()
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .small()
                                    .text_color(p.danger),
                            )
                            .child(
                                div()
                                    .id(("message-error-text", ix))
                                    .test_support()
                                    .a11y_static_text(err.clone())
                                    // Without this the item cannot shrink below its
                                    // unwrapped text, and the end of the error is cut off.
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(ui.px(12.5))
                                    .text_color(p.danger_on_tint)
                                    .child(err.clone()),
                            ),
                    )
                    .when(is_missing_key_error(err), |this| {
                        let error_provider = msg.provider_id.unwrap_or(root.state.active_provider);
                        let view_add_key = view.clone();
                        let view_switch = view.clone();
                        this.child(
                            h_flex()
                                .gap(ui.px(6.))
                                .child(
                                    Button::new(("msg-add-api-key", ix))
                                        .outline()
                                        .xsmall()
                                        .label("Add API key")
                                        .on_click(move |_, window, cx| {
                                            view_add_key.update(cx, |this, cx| {
                                                this.open_provider_settings(
                                                    None,
                                                    error_provider,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                )
                                .child(
                                    Button::new(("msg-switch-model", ix))
                                        .ghost()
                                        .xsmall()
                                        .label("Switch model")
                                        .on_click(move |_, window, cx| {
                                            view_switch.update(cx, |this, cx| {
                                                this.open_model_picker(
                                                    ModelPickerTarget::ActiveChat,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                ),
                        )
                    }),
            ),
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
                        .on_click(move |_, _, cx| {
                            view_next.update(cx, |this, cx| {
                                this.switch_branch(conv_id, msg_id, 1, cx);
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

        if msg.can_be_rated() {
            secondary_left = secondary_left.child(render_rating_buttons(
                view,
                &rating_prefix,
                rated_reply,
                rating,
                &rating_focus,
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
                            if this.refuse_missing_preset(cx) {
                                return;
                            }
                            let use_knowledge = this.state.uses_knowledge();
                            let Some(target) = this
                                .state
                                .active_tree
                                .as_ref()
                                .and_then(|t| t.get(msg_id))
                                .map(|m| this.state.regenerate_target(m))
                            else {
                                return;
                            };
                            let Some((provider_id, provider, model_id)) = target else {
                                this.state.notify_no_local_image_model();
                                cx.notify();
                                return;
                            };
                            let model = ModelSelection {
                                provider_id,
                                provider,
                                model_id: model_id.clone(),
                            };
                            let Ok(provider_id) = this.begin_turn(&model, cx) else {
                                return;
                            };
                            let command = AppCommand::Regenerate {
                                conversation_id: conv_id,
                                assistant_message_id: msg_id,
                                provider_id,
                                provider,
                                model_id,
                                params: this.state.model_params.clone(),
                                use_knowledge,
                                preset_id: this.state.active_preset_for_command(),
                            };
                            this.request_paid_command(
                                PaidAction::Regenerate,
                                conv_id,
                                command,
                                window,
                                cx,
                            );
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

            // Later messages answered the text as it stands, so only the last
            // reply can be extended in place.
            if is_last && can_continue {
                let view_continue = view.clone();
                secondary_left = secondary_left.child(
                    Button::new(SharedString::from(format!("msg-continue-{ix}")))
                        .ghost()
                        .xsmall()
                        .label("Continue")
                        .tooltip("Continue generating from where it stopped")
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
            let label = format!("{words} words · {toks} tok");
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
        let citations_info = (!citations.is_empty())
            .then(|| (citations, root.state.expanded_sources.contains(&msg_id)));

        let tool_cards_data = if msg.tool_calls.is_empty() {
            Vec::new()
        } else {
            msg.tool_calls
                .iter()
                .map(|tc| {
                    let is_primary_pending = first_pending_call_id == Some(tc.id);
                    let output_open = root.state.expanded_tool_outputs.contains(&tc.id);
                    let scoped_key = tc.scoped_tool_key();
                    let allowed = root.state.always_allow_tools.contains(&scoped_key);
                    ToolCardData {
                        id: tc.id,
                        server_id: tc.server_id.clone(),
                        tool_name: tc.tool_name.clone(),
                        scoped_key,
                        destination: tc.destination.clone(),
                        approval: tc.approval.clone(),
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
                        }),
                        is_primary_pending,
                        always_allow: allowed,
                        auto_approved: tc.auto_approved,
                    }
                })
                .collect()
        };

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
            tool_cards_data,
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
                            "{} reasoning matches highlighted",
                            info.find_matches.len()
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
    let sources_block = sources_row.map(|((citations, sources_open), sources_focus)| {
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
            for (c_ix, (cite, (_, link_focus))) in rows.enumerate() {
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
                                ),
                        )
                        .when_some(cite.status_notice(), |this, notice| {
                            this.child(
                                div()
                                    .id(("citation-status", ix * CITATION_IDS_PER_ROW + c_ix))
                                    .test_support()
                                    .a11y_static_text(notice)
                                    .text_size(ui.px(11.))
                                    .text_color(p.warning_on_tint)
                                    .child(notice),
                            )
                        })
                        .when_some(
                            cite.url.clone().zip(link_focus.as_ref()),
                            |row, (url, link_focus)| {
                                // Citation URLs come from search services and providers. The row
                                // cuts long ones, so the tooltip and the label show the real
                                // address too.
                                let destination = describe_destination(&url);
                                row.child(
                                    div()
                                        .id(("citation-link", ix * CITATION_IDS_PER_ROW + c_ix))
                                        .test_support()
                                        .role(AccessRole::Link)
                                        .aria_label(format!("Open {destination}"))
                                        .tooltip(text_tooltip(destination.clone()))
                                        .track_focus(link_focus)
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
                            },
                        )
                        .child(
                            div()
                                .text_size(ui.px(12.))
                                .line_height(ui.px(17.))
                                .text_color(p.muted_foreground)
                                .child(cite.excerpt.clone()),
                        ),
                );
            }
            drawer = drawer.child(list);
        }
        drawer
    });

    // Inline MCP Tool Approval Cards
    let has_tool_calls = !tool_cards_data.is_empty();
    let mut tool_cards = v_flex().w_full().gap(px(10.));
    for ((tc_idx, card), images) in tool_cards_data
        .into_iter()
        .enumerate()
        .zip(tool_card_images)
    {
        tool_cards = tool_cards.child(render_tool_call_card(
            view,
            conv_id,
            msg_id,
            ix,
            tc_idx,
            card,
            images,
            output_focuses[tc_idx].as_ref(),
            cx,
        ));
    }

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
                let view = view.clone();
                menu.item(
                    PopupMenuItem::new(if has_replies {
                        "Delete message and replies…"
                    } else {
                        "Delete message…"
                    })
                    .icon(IconName::Delete)
                    .danger()
                    .on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.state.pending_delete_message_id = Some(msg_id);
                            cx.notify();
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

/// Shown on the approval card in place of the key hints while the composer holds a draft.
const SHORTCUTS_OFF_NOTE: &str = "Shortcuts off: unsent draft";
/// Room for [`SHORTCUTS_OFF_NOTE`] at its 11px text size.
const SHORTCUTS_OFF_NOTE_MIN_WIDTH: f32 = 170.;

#[allow(clippy::too_many_arguments)]
fn render_tool_call_card(
    view: &Entity<ShaleRootView>,
    conv_id: ConversationId,
    msg_id: MessageId,
    row_ix: usize,
    tc_idx: usize,
    card: ToolCardData,
    images: ToolCardImages,
    // Set exactly when the call has an output.
    out_toggle_focus: Option<&FocusHandle>,
    cx: &App,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let ToolCardData {
        id: tc_id,
        server_id,
        tool_name,
        scoped_key: scoped_key_allow,
        destination,
        approval,
        suspended_grant,
        args_preview,
        output,
        is_primary_pending,
        always_allow,
        auto_approved,
    } = card;
    let output_row = output.zip(out_toggle_focus);
    let is_pending = approval == ToolApprovalState::Pending;
    // Only advertise the shortcut keys while they really answer this call. The chips keep their
    // space: a click on a button moves focus, and the button must not shift between mouse down
    // and mouse up.
    let show_shortcut_chips = view.read(cx).approval_hints_visible;
    let draft_blocks_shortcuts = is_primary_pending && view.read(cx).composer_holds_draft(cx);
    let shortcut_chip = move |id: &'static str, label: &'static str, cx: &App| {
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

    let state_label = match &approval {
        ToolApprovalState::Pending => "Pending approval",
        ToolApprovalState::Approved => "Approved",
        ToolApprovalState::Denied { .. } => "Denied",
        ToolApprovalState::Cancelled { .. } => "Cancelled",
    };
    let state_tag = match &approval {
        ToolApprovalState::Pending => Tag::custom(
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
    let (tool_title, tool_hints, shown_definition) = if is_pending {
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
    let args_lines = args_preview.lines;
    let show_copy = !args_preview.nesting_truncated;
    let server_label = approval_args::visible_label(&server_id);
    let tool_label = approval_args::visible_label(&tool_name);
    let view_stop_auto_approve = view.clone();
    let server_id_stop = server_id.clone();
    let tool_name_stop = tool_name.clone();
    let stop_auto_approve_label = format!("Stop auto-approving {server_label}/{tool_label}");

    v_flex()
        .id(("mcp-card", row_ix * 16 + tc_idx))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(if is_pending {
            pending_accent.opacity(0.55)
        } else {
            p.border
        })
        .when(is_pending, |this| this.border_l_4())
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
                            if is_pending {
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
                                .child(server_label),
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
                                .child(tool_label)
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
            if let Some(destination) = destination.as_ref().filter(|_| is_pending) {
                let text = format!(
                    "Sends this query to {}.",
                    approval_args::visible_label(destination)
                );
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
            if let Some(reason) = suspended_grant.filter(|_| is_pending) {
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
                &args_lines,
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
        .when(is_pending, |this| {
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
                                .checked(always_allow)
                                .label(format!(
                                    "Always allow {}/{}",
                                    approval_args::visible_label(&server_id),
                                    approval_args::visible_label(&tool_name),
                                ))
                                .on_change(move |checked, _, cx| {
                                    let key = scoped_key_allow.clone();
                                    let srv = server_id.clone();
                                    let tool = tool_name.clone();
                                    view_allow.update(cx, |this, cx| {
                                        if *checked {
                                            this.state.always_allow_tools.insert(key);
                                        } else {
                                            this.state.always_allow_tools.remove(&key);
                                        }
                                        this.emit_command(
                                            shale_core::AppCommand::SetToolAlwaysAllow {
                                                server_id: srv,
                                                tool_name: tool,
                                                allowed: *checked,
                                                shown_definition: shown_definition
                                                    .clone()
                                                    .filter(|_| *checked),
                                            },
                                        );
                                        cx.notify();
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
                                this.child(shortcut_chip(
                                    "mcp-deny-shortcut",
                                    platform_shortcut("⌘⌫", "Ctrl+Bksp"),
                                    cx,
                                ))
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
                                this.child(shortcut_chip(
                                    "mcp-approve-shortcut",
                                    platform_shortcut("⌘↵", "Ctrl+↵"),
                                    cx,
                                ))
                            }),
                    ),
            )
        })
        .when_some(output_row, |this, (output, out_toggle_focus)| {
            let duration_label = output
                .duration_ms
                .map(|ms| format!("Output · {ms}ms"))
                .unwrap_or_else(|| "Output".into());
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
                        let note =
                            format!("More images in this result, not shown: {hidden_images}");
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
                        let out_box = div()
                            .id(("mcp-out-scroll", row_ix * 16 + tc_idx))
                            .test_support()
                            .a11y_static_text(preview_text.clone())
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
                            .child(preview_text);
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

/// Renders a 48x14px live token-rate sparkline canvas for active streaming turns.
fn render_sparkline(samples: Vec<f32>, stroke_color: Hsla, ui: UiFontScale) -> impl IntoElement {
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
    .w(ui.px(48.))
    .h(ui.px(14.))
}

/// Keeps a sideways swipe over a code block with long lines inside that block, as tables do.
///
/// gpui-kit covers a code block with a wheel mask for the vertical axis only. gpui does not stop a
/// scroll event at the element that used it, so without a horizontal mask one swipe would move the
/// code and every scroller around it, such as the Arena column track. Blocks whose lines all fit
/// get no mask, so a swipe over them still reaches the scroller outside.
fn code_block_sideways_mask(
    block: &gpui_kit::base::text::CodeBlock,
    window: &mut Window,
    cx: &mut App,
) -> Option<impl IntoElement> {
    // gpui-kit does not hand out the block's scroll handle. This is the key it stores the handle
    // under, and the action bar is built in the same element scope, so both get the same handle.
    let scroll_key = ("codeblock-scroll", block.span?.start);
    let scroll_handle = window
        .use_keyed_state(scroll_key, cx, |_, _| ScrollHandle::default())
        .read(cx)
        .clone();
    // The action bar only covers a corner, so the mask is placed over the block by hand. The block
    // is laid out before its actions, so the handle already has this frame's size.
    let mask = canvas(
        move |_, window, cx| {
            if scroll_handle.max_offset().x <= px(0.5) {
                return None;
            }
            let viewport = scroll_handle.bounds();
            let mut mask = div()
                .relative()
                .w(viewport.size.width)
                .h(viewport.size.height)
                .child(ScrollableMask::new(Axis::Horizontal, &scroll_handle))
                .into_any_element();
            mask.prepaint_as_root(viewport.origin, viewport.size.into(), window, cx);
            Some(mask)
        },
        |_, mask, window, cx| {
            if let Some(mut mask) = mask {
                mask.paint(window, cx);
            }
        },
    )
    .absolute()
    .size_0();
    Some(mask)
}

/// Shared corner action bar for Markdown fenced code blocks (`lang` pill + `Copy` button).
pub fn code_block_copy_actions(
    block: &gpui_kit::base::text::CodeBlock,
    window: &mut Window,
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
    let ui = UiFontScale::from_app(cx);
    let sideways_mask = code_block_sideways_mask(block, window, cx);
    h_flex()
        .children(sideways_mask)
        .gap(px(6.))
        .items_center()
        .px(px(4.))
        .child(
            div()
                .text_size(ui.px(11.))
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

/// Corner action bar for chat Markdown fenced code blocks (`lang` pill + `Open in Pane` + `Copy`).
pub(crate) fn code_block_actions_with_pane(
    block: &gpui_kit::base::text::CodeBlock,
    workspace: gpui_kit::WeakEntity<crate::views::ShaleRootView>,
    msg_id: shale_core::MessageId,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let code = block.code();
    let code_for_pane = code.to_string();
    let raw_lang = block.lang().map(|l| l.to_string());
    let lang = raw_lang
        .as_deref()
        .map(|l| l.to_lowercase())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "code".into());
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let sideways_mask = code_block_sideways_mask(block, window, cx);
    h_flex()
        .children(sideways_mask)
        .gap(px(4.))
        .items_center()
        .px(px(4.))
        .child(
            div()
                .text_size(ui.px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(lang),
        )
        .child(
            Button::new("open-code-block-in-pane")
                .ghost()
                .xsmall()
                .icon(IconName::ExternalLink)
                .label("Open in Pane")
                .tooltip("Open in Artifact / Diff Side Pane")
                .on_click(move |_, window, cx| {
                    let _ = workspace.update(cx, |this, cx| {
                        this.open_artifact_from_code_block(
                            msg_id,
                            raw_lang.clone(),
                            code_for_pane.clone(),
                            window,
                            cx,
                        );
                    });
                }),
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

/// Title and behavior hints of a pending tool, as claimed by its server.
///
/// The raw tool name stays in the card header and the row says that the claims
/// are unverified, so a server cannot pass a tool off as something harmless.
pub(super) fn render_tool_hints(
    id: gpui_kit::ElementId,
    title: Option<String>,
    hints: &[McpToolHint],
    p: ShalePalette,
    ui: UiFontScale,
) -> impl IntoElement + use<> {
    let aria = title
        .iter()
        .map(String::as_str)
        .chain(hints.iter().map(|hint| hint.label()))
        .chain(["Reported by the server, not verified"])
        .collect::<Vec<_>>()
        .join(". ");
    h_flex()
        .id(id)
        .test_support()
        .a11y_static_text(aria)
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .children(title.map(|title| {
            div()
                .min_w_0()
                .text_size(ui.px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .truncate()
                .child(title)
        }))
        .children(hints.iter().map(|hint| {
            let color = match hint {
                McpToolHint::Destructive => p.danger,
                McpToolHint::OpenWorld => p.warning,
                // Neutral on purpose: an unverified "Read-only" must not look
                // like Shale vouches for the call.
                McpToolHint::ReadOnly => p.muted_foreground,
            };
            let (tint, text) = match hint {
                McpToolHint::OpenWorld => (p.warning_tint(0.14), p.warning_on_tint),
                _ => (color.opacity(0.14), color),
            };
            Tag::custom(tint, text, color.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child(hint.label()),
                )
        }))
        .child(
            div()
                .text_size(ui.px(11.))
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child("Reported by the server, not verified"),
        )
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

/// Says why Shale asks about a call to a tool that is always allowed.
fn suspended_grant_note(tc: &ToolCallRecord) -> Option<String> {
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
pub(super) fn render_syntax_json_box(
    lines: &[approval_args::ArgLine],
    id: gpui_kit::ElementId,
    aria_label: SharedString,
    p: ShalePalette,
    ui: UiFontScale,
    mono: SharedString,
) -> impl IntoElement + use<> {
    let mut box_el = v_flex()
        .id(id)
        .test_support()
        .a11y_static_text(aria_label)
        .w_full()
        .min_w_0()
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(p.muted)
        .border_1()
        .border_color(p.border_subtle)
        .font_family(mono)
        .text_size(ui.px(12.))
        .line_height(ui.px(17.))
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
    build_markdown_style_with_typography(p, 14.0, 1.55, UiFontScale::default())
}

/// Builds Shale's [`TextViewStyle`] scaled to the active `prose_size_px` (`12.0..=20.0`)
/// and `line_height` (`1.3..=1.9`), with heading sizes enlarged by the UI zoom `ui`.
#[must_use]
pub fn build_markdown_style_with_typography(
    p: ShalePalette,
    prose_size_px: f32,
    line_height: f32,
    ui: UiFontScale,
) -> TextViewStyle {
    let prose = prose_size_px.clamp(12.0, 20.0);
    let lh = line_height.clamp(1.3, 1.9);
    let gap_rem = (0.45 * (lh / 1.55)).clamp(0.32, 0.70);

    let mut code_block = StyleRefinement::default()
        .max_h(px(400.))
        .pt(ui.px(22.))
        .pb(px(8.))
        .px(px(12.))
        .rounded_md()
        .border_1()
        .border_color(p.border)
        .bg(p.muted);
    // As a plain block, the text is laid out at the width of the box, so gpui sees nothing to scroll
    // sideways and cuts long lines. A grid column grows to the longest line instead.
    code_block.display = Some(Display::Grid);
    code_block.overflow.x = Some(Overflow::Scroll);
    code_block.overflow.y = Some(Overflow::Scroll);
    code_block.text.white_space = Some(gpui_kit::WhiteSpace::Nowrap);

    let mut table = StyleRefinement::default()
        .rounded(px(8.))
        .border_1()
        .border_color(p.border);
    table.overflow.x = Some(Overflow::Scroll);

    let table_head = StyleRefinement::default().bg(p.muted);
    // Explicit pixel horizontal cell padding overrides `gpui-kit`'s default `.px_3()`
    // (`0.75rem` per side) so `table_cell_padding_x` matches the actual rendered padding
    // at every `rem_size` / UI font scale (85%–140% and 12px–20px prose). Without this,
    // `gpui-kit` budgets a fixed `24px` (`CELL_PAD_PX`) while `.px_3()` expands with
    // `rem_size` (e.g. `29.4px` at 140%), shrinking available cell text width and causing
    // short words and numbers (`Budget`, `#9999`, `10,000`) to wrap mid-word / mid-digit.
    let table_cell = StyleRefinement::default().px(px(12.)).py(px(7.));

    TextViewStyle::default()
        .paragraph_gap(gpui_kit::rems(gap_rem))
        .heading_font_size(move |level, _base| match level {
            1 => ui.px((prose + 2.0).clamp(14.0, 24.0)),
            2 => ui.px((prose + 1.0).clamp(13.0, 22.0)),
            3 => ui.px(prose),
            4 => ui.px((prose - 1.0).clamp(11.0, 19.0)),
            _ => ui.px((prose - 1.0).clamp(11.0, 19.0)),
        })
        .code_block(code_block)
        .table(table)
        .table_head(table_head)
        .table_cell(table_cell)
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

/// Builds GPUI [`HighlightStyle`] runs for In-Chat Find occurrences within a text slice.
///
/// Inactive occurrences receive a warm translucent highlight; the active occurrence
/// (`global_ix == active_match_ix`) receives a stronger primary accent fill and contrasting text.
pub(crate) fn build_in_chat_highlight_styles(
    matches: &[(usize, Range<usize>)],
    active_match_ix: usize,
    text: &str,
    p: ShalePalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut highlights = Vec::with_capacity(matches.len());
    let mut prev_end = 0usize;
    for (global_ix, range) in matches {
        if range.start >= range.end
            || range.end > text.len()
            || range.start < prev_end
            || !text.is_char_boundary(range.start)
            || !text.is_char_boundary(range.end)
        {
            continue;
        }
        let style = if *global_ix == active_match_ix {
            HighlightStyle {
                background_color: Some(p.primary),
                color: Some(p.primary_foreground),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            }
        } else {
            HighlightStyle {
                background_color: Some(p.find_match_tint()),
                // Reasoning and quotes use muted text, which is too faint on the highlight.
                color: Some(p.foreground),
                ..Default::default()
            }
        };
        prev_end = range.end;
        highlights.push((range.clone(), style));
    }
    highlights
}

/// Projects message-wide match byte ranges into a block slice `block_start..block_end`.
pub(crate) fn slice_block_matches(
    matches: &[(usize, Range<usize>)],
    block_start: usize,
    block_end: usize,
) -> Vec<(usize, Range<usize>)> {
    let mut out = Vec::new();
    for (global_ix, range) in matches {
        if range.end <= block_start || range.start >= block_end {
            continue;
        }
        let local_start = range.start.saturating_sub(block_start);
        let local_end = range.end.min(block_end).saturating_sub(block_start);
        if local_start < local_end {
            out.push((*global_ix, local_start..local_end));
        }
    }
    out
}

/// Strips opening and closing Markdown code fence delimiter lines if no match falls
/// inside those delimiter lines, translating match offsets into the inner code slice.
fn strip_code_fence_if_safe<'a>(
    raw: &'a str,
    closed: bool,
    matches: &[(usize, Range<usize>)],
) -> (&'a str, Vec<(usize, Range<usize>)>) {
    let Some(first_nl) = raw.find('\n') else {
        return (raw, matches.to_vec());
    };
    let inner_start = first_nl + 1;
    let inner_end = if closed {
        let without_trailing_nl = raw.strip_suffix('\n').unwrap_or(raw);
        without_trailing_nl
            .rfind('\n')
            .map(|pos| pos.max(inner_start))
            .unwrap_or(inner_start)
    } else {
        raw.len()
    };

    if inner_start > inner_end
        || !raw.is_char_boundary(inner_start)
        || !raw.is_char_boundary(inner_end)
    {
        return (raw, matches.to_vec());
    }

    let all_inside = matches
        .iter()
        .all(|(_, r)| r.start >= inner_start && r.end <= inner_end);
    if !all_inside {
        return (raw, matches.to_vec());
    }

    let Some(inner) = raw.get(inner_start..inner_end) else {
        return (raw, matches.to_vec());
    };
    let shifted = matches
        .iter()
        .map(|(ix, r)| (*ix, (r.start - inner_start)..(r.end - inner_start)))
        .collect();
    (inner, shifted)
}

/// Strips leading ATX heading `#` markers and whitespace if no match falls inside that prefix.
fn strip_heading_prefix_if_safe<'a>(
    raw: &'a str,
    matches: &[(usize, Range<usize>)],
) -> (&'a str, Vec<(usize, Range<usize>)>) {
    let trimmed_hashes = raw.trim_start_matches('#');
    let trimmed = trimmed_hashes.trim_start_matches([' ', '\t']);
    let prefix_len = raw.len().saturating_sub(trimmed.len());
    if prefix_len == 0 || !raw.is_char_boundary(prefix_len) {
        return (raw, matches.to_vec());
    }
    let all_after_prefix = matches.iter().all(|(_, r)| r.start >= prefix_len);
    if !all_after_prefix {
        return (raw, matches.to_vec());
    }
    let shifted = matches
        .iter()
        .map(|(ix, r)| (*ix, (r.start - prefix_len)..(r.end - prefix_len)))
        .collect();
    (trimmed, shifted)
}

/// Markdown that the find view shows for a block without a match. Math stays as written there.
pub(crate) fn find_view_markdown(block: &MarkdownBlock, markdown: &str) -> String {
    if matches!(block.kind, MarkdownBlockKind::CodeFence { .. }) {
        markdown.to_owned()
    } else {
        escape_math_fences(markdown).into_owned()
    }
}

/// Renders a message body with visible `StyledText::with_highlights` spans on every
/// block containing In-Chat Find matches, while keeping non-matching blocks on the
/// standard rich Markdown/Math/Mermaid renderer.
#[allow(clippy::too_many_arguments)]
fn render_highlighted_message_body(
    msg_id: MessageId,
    row_ix: usize,
    content: &str,
    matches: &[(usize, Range<usize>)],
    active_match_ix: usize,
    is_assistant: bool,
    is_streaming: bool,
    reduced_motion: bool,
    prose_size_px: f32,
    line_height: f32,
    available_width: Option<f32>,
    p: ShalePalette,
    cx: &App,
) -> gpui_kit::AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let md_style = build_markdown_style_with_typography(p, prose_size_px, line_height, ui);
    let bq_style = build_blockquote_style(p);
    let blocks = split_message_blocks(content, is_streaming);

    // Verify every match falls inside at least one parsed block; otherwise fall back
    // to highlighting the full message string so no counted occurrence is ever dropped.
    let all_covered = !blocks.is_empty()
        && matches.iter().all(|(_, r)| {
            blocks.iter().any(|b| {
                let (bs, be) = match b {
                    RichBlock::Markdown(mb) => (mb.start, mb.end),
                    RichBlock::MathDisplay { start, end, .. }
                    | RichBlock::Mermaid { start, end, .. } => (*start, *end),
                };
                r.start >= bs && r.end <= be
            })
        });

    if !all_covered {
        let highlights = build_in_chat_highlight_styles(matches, active_match_ix, content, p);
        return div()
            .id(SharedString::from(format!("msg-find-highlights-{row_ix}")))
            .role(AccessRole::Label)
            .aria_value(content.to_owned())
            .test_support()
            .aria_label(format!("{} matches highlighted", matches.len()))
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .line_height(ui.px(21.))
            .child(StyledText::new(content.to_owned()).with_highlights(highlights))
            .into_any_element();
    }

    let mut children: Vec<gpui_kit::AnyElement> = Vec::with_capacity(blocks.len());
    let mut dedenter = ListTextDedenter::for_single_blocks();
    for (block_idx, block) in blocks.into_iter().enumerate() {
        let markdown = dedenter.dedent(content, &block, block.as_str(content));
        match block {
            RichBlock::Markdown(mb) => {
                let raw = mb.as_str(content);
                let block_matches = slice_block_matches(matches, mb.start, mb.end);
                if block_matches.is_empty() {
                    if raw.trim().is_empty() {
                        continue;
                    }
                    let id: ElementId = (
                        "msg-md-find",
                        uuid_element_key(msg_id.as_uuid(), block_idx as u64),
                    )
                        .into();
                    children.push(
                        model_markdown(id, find_view_markdown(&mb, &markdown))
                            .style(md_style.clone())
                            .blockquote_style(bq_style.clone())
                            .selectable(true)
                            .stream_fade(is_assistant && is_streaming && !reduced_motion)
                            .code_block_actions(code_block_copy_actions)
                            .into_any_element(),
                    );
                    continue;
                }

                match mb.kind {
                    MarkdownBlockKind::CodeFence {
                        language, closed, ..
                    } => {
                        let (code_text, shifted) =
                            strip_code_fence_if_safe(raw, closed, &block_matches);
                        let highlights =
                            build_in_chat_highlight_styles(&shifted, active_match_ix, code_text, p);
                        let lang_label = language
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("code")
                            .to_lowercase();
                        children.push(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .rounded_md()
                                .border_1()
                                .border_color(p.border)
                                .bg(p.muted)
                                .overflow_hidden()
                                .child(
                                    h_flex()
                                        .px(px(12.))
                                        .pt(px(6.))
                                        .pb(px(2.))
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(ui.px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .font_family(mono.clone())
                                                .text_color(p.muted_foreground)
                                                .child(lang_label),
                                        ),
                                )
                                .child(
                                    div()
                                        .id((
                                            "msg-find-code",
                                            uuid_element_key(msg_id.as_uuid(), block_idx as u64),
                                        ))
                                        .w_full()
                                        .overflow_x_scroll()
                                        .px(px(12.))
                                        .pb(px(8.))
                                        .font_family(mono.clone())
                                        .text_size(ui.px(12.5))
                                        .line_height(ui.px(18.))
                                        .child(
                                            StyledText::new(code_text.to_owned())
                                                .with_highlights(highlights),
                                        ),
                                )
                                .into_any_element(),
                        );
                    }
                    MarkdownBlockKind::Heading { level } => {
                        let (heading_text, shifted) =
                            strip_heading_prefix_if_safe(raw, &block_matches);
                        let highlights = build_in_chat_highlight_styles(
                            &shifted,
                            active_match_ix,
                            heading_text,
                            p,
                        );
                        let size = match level {
                            1 => ui.px(16.),
                            2 => ui.px(15.),
                            3 => ui.px(14.),
                            _ => ui.px(13.),
                        };
                        children.push(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(size)
                                .font_weight(FontWeight::SEMIBOLD)
                                .line_height(ui.px(22.))
                                .child(
                                    StyledText::new(heading_text.to_owned())
                                        .with_highlights(highlights),
                                )
                                .into_any_element(),
                        );
                    }
                    MarkdownBlockKind::Blockquote => {
                        let highlights =
                            build_in_chat_highlight_styles(&block_matches, active_match_ix, raw, p);
                        children.push(
                            div()
                                .w_full()
                                .min_w_0()
                                .border_l_2()
                                .border_color(p.primary.opacity(0.55))
                                .pl(px(14.))
                                .ml(px(-2.))
                                .text_color(p.muted_foreground)
                                .whitespace_normal()
                                .line_height(ui.px(21.))
                                .child(StyledText::new(raw.to_owned()).with_highlights(highlights))
                                .into_any_element(),
                        );
                    }
                    MarkdownBlockKind::Paragraph
                    | MarkdownBlockKind::List { .. }
                    | MarkdownBlockKind::Table { .. }
                    | MarkdownBlockKind::ThematicBreak => {
                        let highlights =
                            build_in_chat_highlight_styles(&block_matches, active_match_ix, raw, p);
                        children.push(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .line_height(ui.px(21.))
                                .child(StyledText::new(raw.to_owned()).with_highlights(highlights))
                                .into_any_element(),
                        );
                    }
                }
            }
            RichBlock::MathDisplay { start, end, .. } | RichBlock::Mermaid { start, end, .. } => {
                let raw = content.get(start..end).unwrap_or("");
                let block_matches = slice_block_matches(matches, start, end);
                if block_matches.is_empty() {
                    children.push(crate::views::rich_blocks::render_rich_message_body(
                        msg_id,
                        row_ix,
                        SharedString::from(raw.to_owned()),
                        is_assistant,
                        is_streaming,
                        reduced_motion,
                        None,
                        prose_size_px,
                        line_height,
                        available_width,
                        p,
                        cx,
                    ));
                } else {
                    let highlights =
                        build_in_chat_highlight_styles(&block_matches, active_match_ix, raw, p);
                    children.push(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded_md()
                            .border_1()
                            .border_color(p.border)
                            .bg(p.muted)
                            .font_family(mono.clone())
                            .text_size(ui.px(12.5))
                            .line_height(ui.px(18.))
                            .whitespace_normal()
                            .child(StyledText::new(raw.to_owned()).with_highlights(highlights))
                            .into_any_element(),
                    );
                }
            }
        }
    }

    v_flex()
        .id(SharedString::from(format!("msg-find-highlights-{row_ix}")))
        .role(AccessRole::Group)
        .test_support()
        .aria_label(format!("{} matches highlighted", matches.len()))
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .children(children)
        .into_any_element()
}

/// Formats a throughput rate as `"{n} tok/s"`, returning `None` when the rate
/// is zero, non-finite, or would round to `"0 tok/s"`.
pub(crate) fn format_tokens_per_sec(tokens_per_sec: f64) -> Option<String> {
    if !tokens_per_sec.is_finite() || tokens_per_sec < 0.5 {
        return None;
    }
    let rounded = tokens_per_sec.round().max(1.0);
    Some(format!("{rounded:.0} tok/s"))
}

#[cfg(test)]
mod in_chat_find_highlight_tests {
    use gpui_kit::rgb;

    use super::*;

    fn test_palette() -> ShalePalette {
        let primary: Hsla = rgb(0x7C_8C_FF).into();
        let primary_fg: Hsla = rgb(0x0F_10_13).into();
        let warning: Hsla = rgb(0xE8_B0_4B).into();
        let bg: Hsla = rgb(0x0F_10_13).into();
        ShalePalette {
            is_dark: true,
            background: bg,
            surface: bg,
            sidebar_hover: bg,
            elevated: bg,
            popover: bg,
            muted: bg,
            border: bg,
            border_subtle: bg,
            input_border: bg,
            foreground: primary_fg,
            muted_foreground: primary_fg,
            tertiary: primary_fg,
            primary,
            primary_hover: primary,
            primary_foreground: primary_fg,
            ring: primary,
            selection: primary,
            success: primary,
            warning,
            warning_on_tint: warning,
            primary_on_tint: primary,
            success_on_tint: primary,
            danger_on_tint: warning,
            danger: warning,
            info: primary,
            syntax_key: primary,
            syntax_string: primary,
            syntax_number: primary,
            syntax_punct: primary,
            high_visibility_focus_ring: false,
            always_visible_focus_rings: false,
        }
    }

    #[test]
    fn build_in_chat_highlight_styles_distinguishes_active_and_inactive_matches() {
        let p = test_palette();
        let text = "verified café verified 🚀 end!";
        // `café` is bytes 9..14 (`é` is bytes 12..14), `🚀` is bytes 24..28.
        // Include a mid-codepoint range (12..13), an overlapping range (14..20 after 15..23),
        // and an out-of-bounds range (100..120) — all must be safely skipped.
        let matches = vec![
            (0, 0..8),
            (99, 12..13),  // non-char-boundary inside 'é'
            (1, 15..23),   // active match "verified"
            (98, 20..24),  // overlaps previous match (20 < 23)
            (97, 25..28),  // non-char-boundary inside '🚀'
            (2, 100..120), // out-of-bounds
        ];
        let styles = build_in_chat_highlight_styles(&matches, 1, text, p);
        assert_eq!(
            styles.len(),
            2,
            "malformed, overlapping, non-char-boundary, and out-of-bounds ranges must be skipped"
        );

        // Inactive match 0: translucent warning fill with full-strength text
        assert_eq!(styles[0].0, 0..8);
        assert_eq!(styles[0].1.background_color, Some(p.find_match_tint()));
        assert_eq!(styles[0].1.color, Some(p.foreground));
        assert_eq!(styles[0].1.font_weight, None);

        // Active match 1: strong primary accent fill + contrasting foreground + semibold
        assert_eq!(styles[1].0, 15..23);
        assert_eq!(styles[1].1.background_color, Some(p.primary));
        assert_eq!(styles[1].1.color, Some(p.primary_foreground));
        assert_eq!(styles[1].1.font_weight, Some(FontWeight::SEMIBOLD));
    }

    #[test]
    fn slice_block_matches_and_fence_stripping_preserve_all_occurrences() {
        let code_block = "```rust\nlet verified = true;\n// verified\n```";
        let ranges = crate::state::find_case_insensitive_ranges(code_block, "verified");
        assert_eq!(ranges.len(), 2);
        let indexed: Vec<_> = ranges.into_iter().enumerate().collect();

        let (inner, shifted) = strip_code_fence_if_safe(code_block, true, &indexed);
        assert_eq!(inner, "let verified = true;\n// verified");
        assert_eq!(shifted.len(), 2);
        for (_, r) in &shifted {
            assert_eq!(&inner[r.clone()], "verified");
        }

        // When a match falls inside the opening fence line (e.g. searching "rust"), keep fence intact
        let fence_ranges = crate::state::find_case_insensitive_ranges(code_block, "rust");
        let fence_indexed: Vec<_> = fence_ranges.into_iter().enumerate().collect();
        let (kept, kept_ranges) = strip_code_fence_if_safe(code_block, true, &fence_indexed);
        assert_eq!(kept, code_block);
        assert_eq!(&kept[kept_ranges[0].1.clone()], "rust");

        // Heading prefix stripping preserves matches after `# ` and keeps `#` when searching `#`
        let heading = "## Verified summary";
        let h_ranges: Vec<_> = crate::state::find_case_insensitive_ranges(heading, "verified")
            .into_iter()
            .enumerate()
            .collect();
        let (h_text, h_shifted) = strip_heading_prefix_if_safe(heading, &h_ranges);
        assert_eq!(h_text, "Verified summary");
        assert_eq!(&h_text[h_shifted[0].1.clone()], "Verified");

        // Block slicing translates message-level offsets into block-local offsets
        let projected = slice_block_matches(&[(0, 5..10), (1, 15..20), (2, 30..35)], 12, 25);
        assert_eq!(projected, vec![(1, 3..8)]);
    }

    #[test]
    fn format_tokens_per_sec_never_displays_zero_tok_per_sec() {
        assert_eq!(format_tokens_per_sec(0.0), None);
        assert_eq!(format_tokens_per_sec(-12.5), None);
        assert_eq!(format_tokens_per_sec(0.49), None);
        assert_eq!(format_tokens_per_sec(0.5), Some("1 tok/s".to_string()));
        assert_eq!(format_tokens_per_sec(f64::NAN), None);
        assert_eq!(format_tokens_per_sec(f64::INFINITY), None);
        assert_eq!(format_tokens_per_sec(42.4), Some("42 tok/s".to_string()));
        assert_eq!(format_tokens_per_sec(185.7), Some("186 tok/s".to_string()));
    }

    #[test]
    fn build_markdown_style_uses_explicit_pixel_table_cell_padding_and_scroll() {
        use gpui_kit::{AbsoluteLength, DefiniteLength};

        let p = test_palette();
        let expected_px = Some(DefiniteLength::Absolute(AbsoluteLength::Pixels(px(12.))));
        let expected_py = Some(DefiniteLength::Absolute(AbsoluteLength::Pixels(px(7.))));

        for style in [
            build_markdown_style(p),
            build_markdown_style_with_typography(p, 14.0, 1.55, UiFontScale::default()),
            build_markdown_style_with_typography(p, 20.0, 1.90, UiFontScale::default()),
        ] {
            assert_eq!(
                style.table.overflow.x,
                Some(Overflow::Scroll),
                "tables must scroll horizontally on genuine overflow"
            );
            assert_eq!(
                style.table_cell.padding.left, expected_px,
                "table_cell left padding must be explicit pixels so it stays in sync with gpui-kit measurement across rem scales"
            );
            assert_eq!(
                style.table_cell.padding.right, expected_px,
                "table_cell right padding must be explicit pixels so it stays in sync with gpui-kit measurement across rem scales"
            );
            assert_eq!(style.table_cell.padding.top, expected_py);
            assert_eq!(style.table_cell.padding.bottom, expected_py);
            assert_eq!(
                style.table_cell.text.white_space, None,
                "table cells should still allow long prose columns to wrap"
            );
        }
    }
}
