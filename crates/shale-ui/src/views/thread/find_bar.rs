//! Floating In-Chat Find bar (`Cmd/Ctrl-F`) and highlighted message body renderer.

use std::ops::Range;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    App, Context, ElementId, FontWeight, HighlightStyle, IntoElement, ParentElement as _,
    SharedString, Styled as _, StyledText, Window, div, prelude::*, px,
};
use shale_core::MessageId;
use shale_core::markdown::{MarkdownBlockKind, RichBlock, split_rich_blocks};

use crate::theme::{ShalePalette, popover_shadow, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::rich_blocks::{RichMessageBodyProps, uuid_element_key};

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
                background_color: Some(p.primary.opacity(0.85)),
                color: Some(p.primary_foreground),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            }
        } else {
            HighlightStyle {
                background_color: Some(p.warning.opacity(0.32)),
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

/// Inputs required to render a message body with In-Chat Find match highlights.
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
        p,
    } = props;
    let mono = cx.theme().mono_font_family.clone();
    let md_style = build_markdown_style_with_typography(p, prose_size_px, line_height);
    let bq_style = build_blockquote_style(p);
    let blocks = split_rich_blocks(content);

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
            .test_support()
            .aria_label(format!("{} matches highlighted", matches.len()))
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .line_height(px(21.))
            .child(StyledText::new(content.to_owned()).with_highlights(highlights))
            .into_any_element();
    }

    let mut children: Vec<gpui_kit::AnyElement> = Vec::with_capacity(blocks.len());
    for (block_idx, block) in blocks.into_iter().enumerate() {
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
                        TextView::markdown(id, raw.to_owned())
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
                                                .text_size(px(11.))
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
                                        .text_size(px(12.5))
                                        .line_height(px(18.))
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
                            1 => px(16.),
                            2 => px(15.),
                            3 => px(14.),
                            _ => px(13.),
                        };
                        children.push(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(size)
                                .font_weight(FontWeight::SEMIBOLD)
                                .line_height(px(22.))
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
                                .line_height(px(21.))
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
                                .line_height(px(21.))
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
                        RichMessageBodyProps {
                            msg_id,
                            row_ix,
                            content: SharedString::from(raw.to_owned()),
                            is_assistant,
                            is_streaming,
                            reduced_motion,
                            workspace: None,
                            prose_size_px,
                            line_height,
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
                            .text_size(px(12.5))
                            .line_height(px(18.))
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
        .test_support()
        .aria_label(format!("{} matches highlighted", matches.len()))
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .children(children)
        .into_any_element()
}

#[cfg(test)]
mod in_chat_find_highlight_tests {
    use super::super::markdown::format_tokens_per_sec;
    use gpui_kit::{Hsla, rgb};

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

        // Inactive match 0: translucent warning fill, no foreground override
        assert_eq!(styles[0].0, 0..8);
        assert_eq!(styles[0].1.background_color, Some(p.warning.opacity(0.32)));
        assert_eq!(styles[0].1.color, None);
        assert_eq!(styles[0].1.font_weight, None);

        // Active match 1: strong primary accent fill + contrasting foreground + semibold
        assert_eq!(styles[1].0, 15..23);
        assert_eq!(styles[1].1.background_color, Some(p.primary.opacity(0.85)));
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
}
