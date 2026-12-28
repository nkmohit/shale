//! The bar of find in chat, and the marks of its matches in a message.

use std::ops::Range;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    App, Context, ElementId, FontWeight, HighlightStyle, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, StyledText, Window, div, prelude::*, px,
};
use shale_core::MessageId;
use shale_core::markdown::{
    ListTextDedenter, MarkdownBlock, MarkdownBlockKind, RichBlock, escape_math_fences,
};

use crate::theme::{ShalePalette, UiFontScale, count_label, popover_shadow, tabular_mono_features};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::model_markdown::model_markdown;
use crate::views::rich_blocks::{split_message_blocks, uuid_element_key};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView};

use super::markdown::{
    build_blockquote_style, build_markdown_style_with_typography, code_block_copy_actions,
};

impl ShaleRootView {
    pub(super) fn render_in_chat_find_bar(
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
                                    .aria_label("Find in chat"),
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
pub(super) fn strip_code_fence_if_safe<'a>(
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
pub(super) fn strip_heading_prefix_if_safe<'a>(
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

/// A message body with matches of In-Chat Find, and how to draw it.
pub(super) struct HighlightedBodyProps<'a> {
    pub(super) msg_id: MessageId,
    pub(super) row_ix: usize,
    pub(super) content: &'a str,
    pub(super) matches: &'a [(usize, Range<usize>)],
    pub(super) active_match_ix: usize,
    pub(super) is_assistant: bool,
    pub(super) is_streaming: bool,
    pub(super) reduced_motion: bool,
    pub(super) prose_size_px: f32,
    pub(super) line_height: f32,
    pub(super) available_width: Option<f32>,
    pub(super) p: ShalePalette,
}

/// Renders a message body with visible `StyledText::with_highlights` spans on every
/// block containing In-Chat Find matches, while keeping non-matching blocks on the
/// standard rich Markdown/Math/Mermaid renderer.
pub(super) fn render_highlighted_message_body(
    props: HighlightedBodyProps<'_>,
    cx: &App,
) -> gpui_kit::AnyElement {
    let HighlightedBodyProps {
        msg_id,
        row_ix,
        content,
        matches,
        active_match_ix,
        is_assistant,
        is_streaming,
        reduced_motion,
        prose_size_px,
        line_height,
        available_width,
        p,
    } = props;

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
            .aria_label(format!(
                "{} highlighted",
                count_label(matches.len() as u64, "match", "matches")
            ))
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
                        crate::views::rich_blocks::RichMessageBodyProps {
                            msg_id,
                            row_ix,
                            content: SharedString::from(raw.to_owned()),
                            is_assistant,
                            is_streaming,
                            reduced_motion,
                            workspace: None,
                            managed_stream_state: None,
                            prose_size_px,
                            line_height,
                            available_width,
                            p,
                        },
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
        .aria_label(format!(
            "{} highlighted",
            count_label(matches.len() as u64, "match", "matches")
        ))
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .children(children)
        .into_any_element()
}
