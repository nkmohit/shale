//! Finds display math, its end, and the limits of inline math.

use std::borrow::Cow;

use super::blocks::{
    LineSpan, is_blank, is_fence_close, is_thematic_break, leading_spaces, parse_atx_heading,
    parse_fence_open,
};
use super::list_math::{
    ListNesting, indent_columns, list_marker_len, starts_block, starts_markdown_block,
    strip_indent_columns,
};
use super::rich::{Container, LineCursor};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DisplayMathDelim {
    DoubleDollar,
    Bracket,
}

impl DisplayMathDelim {
    const fn closer(self) -> &'static str {
        match self {
            Self::DoubleDollar => "$$",
            Self::Bracket => r"\]",
        }
    }
}

pub(super) enum DisplayMathOpen<'a> {
    SingleLineClosed {
        inner: &'a str,
    },
    MultiLine {
        delim: DisplayMathDelim,
        first_line_inner: &'a str,
    },
}

pub(super) fn parse_display_math_open(line: &str) -> Option<DisplayMathOpen<'_>> {
    let (spaces, rest) = leading_spaces(line);
    if spaces > 3 {
        return None;
    }

    if let Some(after) = rest.strip_prefix("$$") {
        let trimmed_right = after.trim_end_matches([' ', '\t']);
        if let Some(inner) = strip_unescaped_suffix(trimmed_right, "$$")
            && !contains_unescaped_token(inner, "$$")
        {
            return Some(DisplayMathOpen::SingleLineClosed {
                inner: inner.trim(),
            });
        }
        // Another `$$` mid-line means that the line holds prose or several formulas
        // (`$$a$$ or $$b$$`), so it stays a paragraph with inline math.
        if contains_unescaped_token(trimmed_right, "$$") {
            return None;
        }
        return Some(DisplayMathOpen::MultiLine {
            delim: DisplayMathDelim::DoubleDollar,
            first_line_inner: after.trim(),
        });
    }

    if let Some(after) = rest.strip_prefix(r"\[") {
        let trimmed_right = after.trim_end_matches([' ', '\t']);
        if let Some(inner) = strip_unescaped_suffix(trimmed_right, r"\]")
            && !contains_unescaped_token(inner, r"\]")
        {
            return Some(DisplayMathOpen::SingleLineClosed {
                inner: inner.trim(),
            });
        }
        if contains_unescaped_token(trimmed_right, r"\]") {
            return None;
        }
        return Some(DisplayMathOpen::MultiLine {
            delim: DisplayMathDelim::Bracket,
            first_line_inner: after.trim(),
        });
    }

    None
}

pub(super) fn match_display_math_close(line: &str, delim: DisplayMathDelim) -> Option<&str> {
    let trimmed_right = line.trim_end_matches([' ', '\t']);
    strip_unescaped_suffix(trimmed_right, delim.closer())
}

fn strip_unescaped_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let prefix = s.strip_suffix(suffix)?;
    let trailing_backslashes = prefix.bytes().rev().take_while(|&b| b == b'\\').count();
    if trailing_backslashes % 2 == 0 {
        Some(prefix)
    } else {
        None
    }
}

fn contains_unescaped_token(s: &str, token: &str) -> bool {
    let mut search_from = 0usize;
    while let Some(rel) = s.get(search_from..).and_then(|tail| tail.find(token)) {
        let pos = search_from + rel;
        let prefix = s.get(..pos).unwrap_or("");
        let trailing_backslashes = prefix.bytes().rev().take_while(|&b| b == b'\\').count();
        if trailing_backslashes % 2 == 0 {
            return true;
        }
        search_from = pos + token.len();
    }
    false
}

pub(super) struct DisplayMathBody {
    pub(super) source: String,
    pub(super) closed: bool,
    pub(super) last_idx: usize,
}

/// Reads a multi-line display expression whose opening delimiter is on line `open_idx`, up to its
/// closing delimiter or the end of the input.
///
/// For math in a list item, [`check_nested_math`] has already made sure that all lines up to there
/// are inside the item.
pub(super) fn read_display_math_body(
    input: &str,
    lines: &[LineSpan],
    open_idx: usize,
    delim: DisplayMathDelim,
    first_line_inner: &str,
    nesting: Option<ListNesting>,
) -> DisplayMathBody {
    let mut body_lines: Vec<&str> = Vec::new();
    if !first_line_inner.is_empty() {
        body_lines.push(first_line_inner);
    }
    let mut closed = false;
    let mut last_idx = open_idx;

    for (idx, line) in lines.iter().enumerate().skip(open_idx + 1) {
        let mut text = line.content(input);
        if let Some(nesting) = nesting {
            text = strip_indent_columns(text, nesting.indent);
        }
        last_idx = idx;
        if let Some(before_close) = match_display_math_close(text, delim) {
            let trimmed = before_close.trim();
            if !trimmed.is_empty() {
                body_lines.push(trimmed);
            }
            closed = true;
            break;
        }
        body_lines.push(text);
    }

    DisplayMathBody {
        source: body_lines.join("\n").trim().to_owned(),
        closed,
        last_idx,
    }
}

/// What the lines after a multi-line display math opener in a list item say about it.
pub(super) enum NestedMath {
    /// A block that is closed on this line.
    Block { last_idx: usize },
    /// A block that is still open at the end of the input.
    Unclosed,
    /// Text, because the item ended before the closing delimiter.
    ItemEnded,
    /// Text, because a line in the item cannot be part of the expression.
    NotMath,
    /// Shown as text for now, but text that arrives later can still make it a block.
    Undecided,
}

/// Decides whether a multi-line display math opener in a list item starts a block of its own.
///
/// It does if its closing delimiter is inside the same item. If the input ends before either the
/// delimiter or the end of the item, the opener is an unclosed block unless the text so far reads
/// like prose, so that `$$ is the PID` does not swallow the rest of its item.
///
/// A line that is indented less than the item still belongs to it when it continues a paragraph
/// (`CommonMark` calls this lazy continuation).
///
/// The scan stops at the next delimiter of the same kind, so scanning from every opener of a
/// message stays `O(N)` overall.
pub(super) fn check_nested_math(
    input: &str,
    lines: &[LineSpan],
    open_idx: usize,
    delim: DisplayMathDelim,
    first_line_inner: &str,
    nesting: ListNesting,
) -> NestedMath {
    let is_input_end = |line: &LineSpan| line.end == input.len() && !line.has_newline;
    let mut has_body = !first_line_inner.is_empty();
    let mut reads_like_prose = has_stray_dollar(
        first_line_inner,
        lines.get(open_idx).is_some_and(is_input_end),
    ) || (delim == DisplayMathDelim::Bracket
        && first_line_inner
            .find(['[', ']'])
            .is_some_and(|pos| first_line_inner[pos..].starts_with(']')));
    let mut after_text = true;
    let mut seen_blank = false;
    let mut seen_lazy = false;

    for (idx, line) in lines.iter().enumerate().skip(open_idx + 1) {
        let text = line.content(input);
        // The last line can still change while the message streams.
        let decided = |verdict: NestedMath| {
            if line.has_newline {
                verdict
            } else {
                NestedMath::Undecided
            }
        };
        if is_blank(text) {
            if !line.has_newline {
                // This can become the indentation of the closing delimiter.
                break;
            }
            if seen_lazy {
                return NestedMath::ItemEnded;
            }
            after_text = false;
            seen_blank = true;
            continue;
        }

        let before_close = match_display_math_close(text, delim);
        let is_bare_close = before_close.is_some_and(is_blank);
        let (indent, rest) = indent_columns(text, 0);
        if indent < nesting.content_column {
            if !after_text || (!is_bare_close && starts_block(rest)) {
                return decided(NestedMath::ItemEnded);
            }
            seen_lazy = true;
        }
        // `+ y` is far more often a term of a formula than a list item.
        let starts_other_block = starts_markdown_block(rest) && !rest.starts_with('+');
        if contains_unescaped_token(before_close.unwrap_or(text), delim.closer())
            || (delim == DisplayMathDelim::Bracket && contains_unescaped_token(text, r"\["))
            || parse_fence_open(rest).is_some()
            || (before_close.is_some() && starts_other_block)
        {
            return decided(NestedMath::NotMath);
        }
        has_body |= !is_bare_close;
        if before_close.is_some() {
            return if has_body {
                NestedMath::Block { last_idx: idx }
            } else {
                decided(NestedMath::NotMath)
            };
        }
        reads_like_prose |=
            seen_blank || starts_other_block || has_stray_dollar(text, is_input_end(line));
        after_text = true;
    }

    if has_body && !reads_like_prose {
        NestedMath::Unclosed
    } else {
        NestedMath::Undecided
    }
}

/// Returns `true` if `text` has a `$`, which has no place directly in a display expression. At the
/// end of the input it can be the first half of the closing delimiter.
fn has_stray_dollar(text: &str, is_input_end: bool) -> bool {
    let text = if is_input_end {
        text.strip_suffix('$').unwrap_or(text)
    } else {
        text
    };
    contains_unescaped_token(text, "$")
}

/// Returns the start of the first line between `start` and `end` that ends an expression in the
/// text at `start`: it begins another list item, so that the item of the expression is over, or a
/// code fence. A list marker that is indented at least as far as the text at `start`, or a `+`,
/// can be a term of a formula.
pub(crate) fn inline_math_limit(text: &str, start: usize, end: usize) -> Option<usize> {
    // Checked first so that many single-line spans on one long line stay `O(N)` overall.
    if !text.get(start..end).is_some_and(|span| span.contains('\n')) {
        return None;
    }
    let line_start = text
        .get(..start)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |newline| newline + 1);
    let mut lines = text
        .get(line_start..end)
        .unwrap_or("")
        .split_inclusive('\n');

    let first_line = lines.next().unwrap_or("");
    let mut opener = LineCursor::new(first_line.trim_end_matches(['\r', '\n']));
    // The items and quotes around this text are not known here, so its own indentation counts as
    // the edge of the innermost one.
    opener.base = opener.column;
    let mut quote_depth = 0usize;
    while let Some((container, inner)) = opener.open(false) {
        quote_depth += usize::from(matches!(container, Container::Quote));
        opener = inner;
    }
    let mut offset = line_start + first_line.len();
    for line in lines {
        let mut cursor = LineCursor::new(line.trim_end_matches(['\r', '\n']));
        for _ in 0..quote_depth {
            cursor.base = cursor.column;
            let Some(inner) = cursor.enter_quote() else {
                break;
            };
            cursor = inner;
        }
        let ends_item = cursor.column < opener.column
            && list_marker_len(cursor.rest).is_some()
            && !cursor.rest.starts_with('+');
        cursor.base = cursor.column;
        while let Some((_, inner)) = cursor.open(false) {
            cursor = inner;
        }
        if ends_item || parse_fence_open(cursor.rest).is_some() {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

/// Escapes every `$$` that the Markdown parser of the message view would read as the opening
/// fence of a code-like block.
///
/// The parser does so at the start of any line, also in quotes and list items, and drops the text
/// after the delimiter on that line. Formulas are cards or rendered inline before the text gets
/// there, so such a `$$` is ordinary text or belongs to a formula that is not complete. Escaped,
/// it shows as it was written. Code is unchanged, and so are lines with another `$`, which cannot
/// be a fence.
#[must_use]
pub fn escape_math_fences(markdown: &str) -> Cow<'_, str> {
    if !markdown.contains("$$") {
        return Cow::Borrowed(markdown);
    }
    let mut out = String::new();
    let mut copied = 0usize;
    let mut line_start = 0usize;
    let mut containers: Vec<Container> = Vec::new();
    let mut after_text = false;
    let mut fence: Option<(char, usize)> = None;

    for line in markdown.split_inclusive('\n') {
        let line_end = line_start + line.trim_end_matches(['\r', '\n']).len();
        let mut cursor = LineCursor::new(markdown.get(line_start..line_end).unwrap_or(""));
        line_start += line.len();

        let mut entered = 0usize;
        while let Some(inner) = containers
            .get(entered)
            .and_then(|container| cursor.enter(*container))
        {
            cursor = inner;
            entered += 1;
        }
        if entered < containers.len() {
            let is_lazy = after_text
                && !cursor.rest.is_empty()
                && (cursor.indent() > 3 || !starts_markdown_block(cursor.rest));
            if !is_lazy {
                containers.truncate(entered);
                after_text = false;
                fence = None;
            }
        }
        if let Some((fence_char, fence_len)) = fence {
            if cursor.indent() <= 3 && is_fence_close(cursor.rest, fence_char, fence_len) {
                fence = None;
            }
            continue;
        }
        while let Some((container, inner)) = cursor.open(after_text) {
            containers.push(container);
            cursor = inner;
            after_text = false;
        }

        if cursor.rest.is_empty() {
            after_text = false;
            continue;
        }
        if cursor.indent() > 3 {
            if !after_text {
                // Indented code.
                continue;
            }
            // More text of the paragraph above, even with a list or quote marker in front. The
            // parser can see a container there instead, and escaping changes nothing for text.
            cursor.base = cursor.column;
            while let Some((_, inner)) = cursor.open(false) {
                cursor = inner;
            }
        } else if let Some((fence_char, fence_len, _)) = parse_fence_open(cursor.rest) {
            fence = Some((fence_char, fence_len));
            after_text = false;
            continue;
        }
        let text = cursor.rest;
        after_text = parse_atx_heading(text).is_none() && !is_thematic_break(text);

        let after_dollars = text.trim_start_matches('$');
        let dollar_count = text.len() - after_dollars.len();
        if dollar_count >= 2 && !after_dollars.contains('$') {
            let dollars_start = line_end - text.len();
            out.push_str(markdown.get(copied..dollars_start).unwrap_or(""));
            out.push_str(&r"\$".repeat(dollar_count));
            copied = dollars_start + dollar_count;
        }
    }

    if copied == 0 {
        return Cow::Borrowed(markdown);
    }
    out.push_str(markdown.get(copied..).unwrap_or(""));
    Cow::Owned(out)
}
