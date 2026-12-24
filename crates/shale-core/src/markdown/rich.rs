//! Splits a document into blocks that the renderer draws itself: text, code, math and tables.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::blocks::{
    LineSpan, MarkdownBlock, MarkdownBlockKind, is_blank, is_blockquote, is_fence_close,
    is_thematic_break, parse_atx_heading, parse_fence_open, parse_list_marker, scan_lines,
    starts_table, starts_with_list_indent,
};
use super::display_math::{DisplayMathOpen, parse_display_math_open, read_display_math_body};
use super::list_math::{ListMathLayout, indent_columns, list_marker_len, trim_indent};

// ---------------------------------------------------------------------------
// Rich Block Detection (Display Math & Mermaid Diagrams)
// ---------------------------------------------------------------------------

/// A top-level rich Markdown block produced by [`split_rich_blocks`].
///
/// Promotes display LaTeX math (`$$...$$`, `\[...\]`) and `mermaid` fenced code blocks
/// into dedicated variants while keeping all standard Markdown blocks intact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RichBlock {
    /// Standard Markdown block (heading, paragraph, non-mermaid code fence, table, list, etc.).
    Markdown(MarkdownBlock),
    /// Display LaTeX math block delimited by `$$...$$` or `\[...\]`.
    MathDisplay {
        /// Inner LaTeX source with outer delimiters removed.
        source: String,
        /// `true` once the matching closing delimiter (`$$` or `\]`) has been seen.
        closed: bool,
        /// Inclusive UTF-8 start byte offset in the input string.
        start: usize,
        /// Exclusive UTF-8 end byte offset in the input string.
        end: usize,
    },
    /// Mermaid diagram fenced block (`` ```mermaid `` or `~~~mermaid`).
    Mermaid {
        /// Inner Mermaid diagram source with opening/closing fence lines removed.
        source: String,
        /// `true` once a matching closing fence line has been seen.
        closed: bool,
        /// Inclusive UTF-8 start byte offset in the input string.
        start: usize,
        /// Exclusive UTF-8 end byte offset in the input string.
        end: usize,
    },
}

impl RichBlock {
    /// Returns the half-open UTF-8 byte range `start..end` covered by this block.
    #[must_use]
    pub const fn byte_range(&self) -> Range<usize> {
        match self {
            Self::Markdown(block) => block.byte_range(),
            Self::MathDisplay { start, end, .. } | Self::Mermaid { start, end, .. } => *start..*end,
        }
    }

    /// Returns the source slice covered by this block, or `""` if out of bounds.
    #[must_use]
    pub fn as_str<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.byte_range()).unwrap_or("")
    }

    /// Returns `true` if the block's closing delimiter has been seen (or if it is not a
    /// delimited streaming container).
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        match self {
            Self::Markdown(MarkdownBlock {
                kind: MarkdownBlockKind::CodeFence { closed, .. },
                ..
            }) => *closed,
            Self::Markdown(_) => true,
            Self::MathDisplay { closed, .. } | Self::Mermaid { closed, .. } => *closed,
        }
    }
}

/// Splits `input` into ordered top-level [`RichBlock`] spans in `O(N)` time, detecting
/// display math (`$$...$$`, `\[...\]`) and `mermaid` fenced diagrams alongside standard
/// Markdown blocks.
///
/// Display math on its own lines inside a list item, at any nesting depth, is a separate block
/// between the list text before and after it, and starts at its delimiter rather than at the
/// list indentation. Math inside a blockquote stays part of the [`MarkdownBlockKind::Blockquote`]
/// block.
///
/// Display math in a list item is a block only if its closing delimiter is inside the same item.
/// Without one its lines stay list text. If `input` ends before the item does, the math is an
/// unclosed block as long as the text after the delimiter can still be a formula. For a message
/// that is complete, use [`split_finished_rich_blocks`].
///
/// Unclosed display math at the top level and Mermaid fences remain classified as [`RichBlock::MathDisplay`]
/// / [`RichBlock::Mermaid`] with `closed: false` so streaming renderers can show raw source
/// safely until the closing delimiter arrives.
#[must_use]
pub fn split_rich_blocks(input: &str) -> Vec<RichBlock> {
    split_blocks(input, false)
}

/// Like [`split_rich_blocks`], for a message that gets no more text.
///
/// Display math in a list item that is still unclosed at the end of `input` can no longer be
/// closed, so its lines are list text.
#[must_use]
pub fn split_finished_rich_blocks(input: &str) -> Vec<RichBlock> {
    split_blocks(input, true)
}

fn split_blocks(input: &str, is_finished: bool) -> Vec<RichBlock> {
    let lines = scan_lines(input);
    let list_math = ListMathLayout::scan(input, &lines, is_finished);
    parse_rich_blocks(input, &lines, &list_math)
        .into_iter()
        .map(|pb| pb.block)
        .collect()
}

/// Rich-block counterpart to [`split_frozen_and_tail`].
///
/// Guarantees monotonic UTF-8 byte boundaries while keeping unclosed `$$...$$`, `\[...\]`,
/// and `mermaid` fences in the active tail until closed and newline-terminated.
#[must_use]
pub fn split_rich_frozen_and_tail(input: &str) -> (usize, &str) {
    if input.is_empty() {
        return (0, input);
    }
    let lines = scan_lines(input);
    let list_math = ListMathLayout::scan(input, &lines, false);
    let parsed = parse_rich_blocks(input, &lines, &list_math);
    // Text from here on can still turn into display math.
    let undecided_start = list_math
        .undecided_from
        .and_then(|idx| lines.get(idx))
        .map_or(usize::MAX, |line| line.start);

    if parsed.is_empty() {
        let mut frozen = 0usize;
        for line in &lines {
            if line.has_newline && is_blank(line.content(input)) {
                frozen = line.end;
            } else {
                break;
            }
        }
        let tail = input.get(frozen..).unwrap_or("");
        return (frozen, tail);
    }

    let mut frozen_end = parsed[0].block.byte_range().start;
    for (idx, pb) in parsed.iter().enumerate() {
        let finalized = match &pb.block {
            RichBlock::MathDisplay { closed, .. } | RichBlock::Mermaid { closed, .. } => {
                *closed && pb.last_line_has_newline
            }
            RichBlock::Markdown(block) => match block.kind {
                MarkdownBlockKind::CodeFence { closed, .. } => closed && pb.last_line_has_newline,
                MarkdownBlockKind::Heading { .. } | MarkdownBlockKind::ThematicBreak => {
                    pb.last_line_has_newline
                }
                MarkdownBlockKind::Paragraph
                | MarkdownBlockKind::Table { .. }
                | MarkdownBlockKind::Blockquote
                | MarkdownBlockKind::List { .. } => {
                    pb.followed_by_newline_blank
                        || parsed.get(idx + 1).is_some_and(|next| {
                            next.block.byte_range().start < undecided_start
                                && next.is_irrevocably_started()
                        })
                }
            },
        };

        if finalized && pb.block.byte_range().end <= undecided_start {
            frozen_end = pb.trailing_blank_end;
        } else {
            break;
        }
    }

    let tail = input.get(frozen_end..).unwrap_or("");
    (frozen_end, tail)
}

struct ParsedRichBlock {
    pub(super) block: RichBlock,
    /// Display math nested in a list item. Later text can still turn it back into list text
    /// until it is closed.
    is_nested_math: bool,
    pub(super) first_line_has_newline: bool,
    pub(super) second_line_has_newline: bool,
    pub(super) last_line_has_newline: bool,
    pub(super) followed_by_newline_blank: bool,
    pub(super) trailing_blank_end: usize,
}

impl ParsedRichBlock {
    const fn is_irrevocably_started(&self) -> bool {
        match &self.block {
            RichBlock::MathDisplay { closed, .. } if self.is_nested_math => {
                *closed && self.last_line_has_newline
            }
            RichBlock::Markdown(MarkdownBlock {
                kind: MarkdownBlockKind::Table { .. },
                ..
            }) => self.second_line_has_newline,
            _ => self.first_line_has_newline,
        }
    }
}

fn parse_rich_blocks(
    input: &str,
    lines: &[LineSpan],
    list_math: &ListMathLayout,
) -> Vec<ParsedRichBlock> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let n = lines.len();

    while i < n {
        let line_text = lines[i].content(input);
        if is_blank(line_text) {
            i += 1;
            continue;
        }

        let start_idx = i;
        let block_start = lines[start_idx].start;
        let first_line_has_newline = lines[start_idx].has_newline;

        let (block, end_idx, second_line_has_newline) =
            if let Some((fence_char, fence_len, language)) = parse_fence_open(line_text) {
                let mut closed = false;
                let mut j = i + 1;
                while j < n {
                    if is_fence_close(lines[j].content(input), fence_char, fence_len) {
                        closed = true;
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                let last_idx = j - 1;
                let block_end = lines[last_idx].end;
                let second_nl = lines.get(start_idx + 1).is_some_and(|l| l.has_newline);

                if language
                    .as_deref()
                    .is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid"))
                {
                    let body_start = lines[start_idx].end;
                    let body_end = if closed {
                        lines[last_idx].start
                    } else {
                        block_end
                    };
                    let source = if body_start <= body_end {
                        input
                            .get(body_start..body_end)
                            .unwrap_or("")
                            .trim_end_matches(['\r', '\n'])
                            .to_owned()
                    } else {
                        String::new()
                    };
                    (
                        RichBlock::Mermaid {
                            source,
                            closed,
                            start: block_start,
                            end: block_end,
                        },
                        last_idx,
                        second_nl,
                    )
                } else {
                    (
                        RichBlock::Markdown(MarkdownBlock {
                            kind: MarkdownBlockKind::CodeFence {
                                language,
                                fence_char,
                                fence_len,
                                closed,
                            },
                            start: block_start,
                            end: block_end,
                        }),
                        last_idx,
                        second_nl,
                    )
                }
            } else if let Some(math_open) = list_math.display_math_open(i, line_text) {
                let nesting = list_math.nesting(i);
                // Deeply nested math starts at its delimiter, not at the list indentation, so that
                // its own source slice parses as display math without the list around it.
                let math_start = if parse_display_math_open(line_text).is_none() {
                    block_start + (line_text.len() - trim_indent(line_text).len())
                } else {
                    block_start
                };
                match math_open {
                    DisplayMathOpen::SingleLineClosed { inner } => (
                        RichBlock::MathDisplay {
                            source: inner.to_owned(),
                            closed: true,
                            start: math_start,
                            end: lines[i].end,
                        },
                        i,
                        false,
                    ),
                    DisplayMathOpen::MultiLine {
                        delim,
                        first_line_inner,
                    } => {
                        let body = read_display_math_body(
                            input,
                            lines,
                            i,
                            delim,
                            first_line_inner,
                            nesting,
                        );
                        (
                            RichBlock::MathDisplay {
                                source: body.source,
                                closed: body.closed,
                                start: math_start,
                                end: lines[body.last_idx].end,
                            },
                            body.last_idx,
                            lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                        )
                    }
                }
            } else if let Some(level) = parse_atx_heading(line_text) {
                (
                    RichBlock::Markdown(MarkdownBlock {
                        kind: MarkdownBlockKind::Heading { level },
                        start: block_start,
                        end: lines[i].end,
                    }),
                    i,
                    false,
                )
            } else if is_thematic_break(line_text) {
                (
                    RichBlock::Markdown(MarkdownBlock {
                        kind: MarkdownBlockKind::ThematicBreak,
                        start: block_start,
                        end: lines[i].end,
                    }),
                    i,
                    false,
                )
            } else if is_blockquote(line_text) {
                let mut j = i + 1;
                while j < n && is_blockquote(lines[j].content(input)) {
                    j += 1;
                }
                let last_idx = j - 1;
                (
                    RichBlock::Markdown(MarkdownBlock {
                        kind: MarkdownBlockKind::Blockquote,
                        start: block_start,
                        end: lines[last_idx].end,
                    }),
                    last_idx,
                    lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                )
            } else if let Some(column_count) = starts_table(input, lines, i) {
                let delim_has_newline = lines.get(i + 1).is_some_and(|l| l.has_newline);
                let mut j = i + 2;
                while j < n {
                    let next_text = lines[j].content(input);
                    if is_blank(next_text)
                        || !next_text.as_bytes().contains(&b'|')
                        || parse_fence_open(next_text).is_some()
                        || list_math.display_math_open(j, next_text).is_some()
                        || parse_atx_heading(next_text).is_some()
                        || is_thematic_break(next_text)
                        || is_blockquote(next_text)
                        || parse_list_marker(next_text).is_some()
                    {
                        break;
                    }
                    j += 1;
                }
                let row_count = j - (i + 2);
                let last_idx = j - 1;
                (
                    RichBlock::Markdown(MarkdownBlock {
                        kind: MarkdownBlockKind::Table {
                            column_count,
                            row_count,
                        },
                        start: block_start,
                        end: lines[last_idx].end,
                    }),
                    last_idx,
                    delim_has_newline,
                )
            } else if let Some(ordered) = parse_list_marker(line_text) {
                let mut j = i + 1;
                while j < n {
                    let next_text = lines[j].content(input);
                    if is_blank(next_text)
                        || parse_fence_open(next_text).is_some()
                        || list_math.display_math_open(j, next_text).is_some()
                        || parse_atx_heading(next_text).is_some()
                        || is_thematic_break(next_text)
                        || is_blockquote(next_text)
                        || starts_table(input, lines, j).is_some()
                    {
                        break;
                    }
                    if let Some(next_ordered) = parse_list_marker(next_text) {
                        if next_ordered != ordered {
                            break;
                        }
                        j += 1;
                        continue;
                    }
                    if starts_with_list_indent(next_text) {
                        j += 1;
                    } else {
                        break;
                    }
                }
                let last_idx = j - 1;
                (
                    RichBlock::Markdown(MarkdownBlock {
                        kind: MarkdownBlockKind::List { ordered },
                        start: block_start,
                        end: lines[last_idx].end,
                    }),
                    last_idx,
                    lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                )
            } else {
                let mut j = i + 1;
                while j < n {
                    let next_text = lines[j].content(input);
                    if is_blank(next_text)
                        || parse_fence_open(next_text).is_some()
                        || list_math.display_math_open(j, next_text).is_some()
                        || parse_atx_heading(next_text).is_some()
                        || is_thematic_break(next_text)
                        || is_blockquote(next_text)
                        || parse_list_marker(next_text).is_some()
                        || starts_table(input, lines, j).is_some()
                    {
                        break;
                    }
                    j += 1;
                }
                let last_idx = j - 1;
                (
                    RichBlock::Markdown(MarkdownBlock {
                        kind: MarkdownBlockKind::Paragraph,
                        start: block_start,
                        end: lines[last_idx].end,
                    }),
                    last_idx,
                    lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                )
            };

        let block_end = lines[end_idx].end;
        let last_line_has_newline = lines[end_idx].has_newline;

        let mut blank_cursor = end_idx + 1;
        let mut followed_by_newline_blank = false;
        let mut trailing_blank_end = block_end;
        while blank_cursor < n && is_blank(lines[blank_cursor].content(input)) {
            if lines[blank_cursor].has_newline {
                followed_by_newline_blank = true;
                trailing_blank_end = lines[blank_cursor].end;
                blank_cursor += 1;
            } else {
                break;
            }
        }

        out.push(ParsedRichBlock {
            is_nested_math: list_math.nesting(start_idx).is_some(),
            block,
            first_line_has_newline,
            second_line_has_newline,
            last_line_has_newline,
            followed_by_newline_blank,
            trailing_blank_end,
        });

        i = end_idx + 1;
    }

    out
}

/// A list item or quote that is open at a line, for [`escape_math_fences`].
#[derive(Clone, Copy)]
pub(super) enum Container {
    /// Columns from the edge of the enclosing container to the item's text.
    Item(usize),
    Quote,
}

/// The unread part of a line and where it starts.
#[derive(Clone, Copy)]
pub(super) struct LineCursor<'a> {
    /// Column where the text of the innermost entered container starts.
    pub(super) base: usize,
    /// Column of the first character of `rest`.
    pub(super) column: usize,
    /// The text without its indentation.
    pub(super) rest: &'a str,
}

impl<'a> LineCursor<'a> {
    pub(super) fn new(line: &'a str) -> Self {
        let (column, rest) = indent_columns(line, 0);
        Self {
            base: 0,
            column,
            rest,
        }
    }

    /// Indentation of the text within its container.
    pub(super) const fn indent(self) -> usize {
        self.column.saturating_sub(self.base)
    }

    /// Returns the cursor behind the quote marker that starts the text, if there is one.
    pub(super) fn enter_quote(self) -> Option<Self> {
        if self.indent() > 3 {
            return None;
        }
        let after = self.rest.strip_prefix('>')?;
        let marker_end = self.column + 1;
        let (column, rest) = indent_columns(after, marker_end);
        Some(Self {
            base: marker_end + usize::from(column > marker_end),
            column,
            rest,
        })
    }

    /// Returns the cursor behind the container markers of `self` that belong to `container`.
    pub(super) fn enter(self, container: Container) -> Option<Self> {
        match container {
            Container::Quote => self.enter_quote(),
            Container::Item(width) => {
                (self.rest.is_empty() || self.indent() >= width).then(|| Self {
                    base: self.base + width,
                    ..self
                })
            }
        }
    }

    /// Opens the container whose marker starts the text, if there is one. `after_text` tells
    /// whether the line would interrupt a paragraph, which not every list item can.
    pub(super) fn open(self, after_text: bool) -> Option<(Container, Self)> {
        if let Some(inner) = self.enter_quote() {
            return Some((Container::Quote, inner));
        }
        if self.indent() > 3 || is_thematic_break(self.rest) {
            return None;
        }
        let digits = self.rest.bytes().take_while(u8::is_ascii_digit).count();
        let is_empty_item = match self.rest.get(digits..) {
            Some("." | ")") => (1..=9).contains(&digits),
            Some("-" | "*" | "+") => digits == 0,
            _ => false,
        };
        let marker_len = if is_empty_item {
            digits + 1
        } else {
            list_marker_len(self.rest)?
        };
        let marker_end = self.column + marker_len;
        let (column, rest) = indent_columns(self.rest.get(marker_len..)?, marker_end);
        if after_text && (rest.is_empty() || (digits > 0 && self.rest.get(..digits) != Some("1"))) {
            return None;
        }
        // As in `OpenListItems::open_items`: the item can start with indented code.
        let base = if rest.is_empty() || column - marker_end > 4 {
            marker_end + 1
        } else {
            column
        };
        let container = Container::Item(base - self.base);
        Some((container, Self { base, column, rest }))
    }
}
