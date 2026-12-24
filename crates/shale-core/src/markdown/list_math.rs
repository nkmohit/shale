//! Display math inside list items.

use super::blocks::{
    LineSpan, is_blank, is_blockquote, is_fence_close, is_thematic_break, parse_atx_heading,
    parse_fence_open, parse_list_marker,
};
use super::display_math::{
    DisplayMathDelim, DisplayMathOpen, NestedMath, check_nested_math, match_display_math_close,
    parse_display_math_open, read_display_math_body,
};

/// Position of a display math opener relative to the list item that contains it.
#[derive(Clone, Copy)]
pub(super) struct ListNesting {
    /// Column of the opening delimiter.
    pub(super) indent: usize,
    /// Column where the containing item's content starts. A line indented less ends the item.
    pub(super) content_column: usize,
}

/// Returns `true` if `rest`, a line without its indentation, starts a block and therefore cannot
/// continue the paragraph above it.
pub(super) fn starts_block(rest: &str) -> bool {
    starts_markdown_block(rest) || parse_display_math_open(rest).is_some()
}

/// Like [`starts_block`], for lines whose display math delimiters are known to be text.
pub(super) fn starts_markdown_block(rest: &str) -> bool {
    parse_list_marker(rest).is_some()
        || parse_fence_open(rest).is_some()
        || parse_atx_heading(rest).is_some()
        || is_thematic_break(rest)
        || is_blockquote(rest)
}

/// The list items that are open at a line, tracked by the columns where their content starts.
#[derive(Debug, Clone, Default)]
pub(super) struct OpenListItems {
    /// Content columns, outermost first.
    pub(super) columns: Vec<usize>,
    /// Whether the previous line was paragraph text, which the next line may continue.
    pub(super) after_text: bool,
}

impl OpenListItems {
    pub(super) fn content_column(&self) -> usize {
        self.columns.last().copied().unwrap_or(0)
    }

    /// Closes the items that end before a non-blank line. Returns `true` if the line is indented
    /// less than its item but continues the item's paragraph, which leaves the item open.
    pub(super) fn enter_line(&mut self, indent: usize, starts_block: bool) -> bool {
        if indent >= self.content_column() {
            return false;
        }
        if self.after_text && !starts_block {
            return true;
        }
        while self.content_column() > indent {
            self.columns.pop();
        }
        false
    }

    /// Opens the items whose markers start the line. Returns the column and the text after them.
    pub(super) fn open_items<'a>(&mut self, indent: usize, mut rest: &'a str) -> (usize, &'a str) {
        let mut column = indent;
        if is_thematic_break(rest) {
            return (column, rest);
        }
        while column.saturating_sub(self.content_column()) <= 3
            && let Some(marker_len) = list_marker_len(rest)
        {
            let marker_end = column + marker_len;
            let (text_column, text) =
                indent_columns(rest.get(marker_len..).unwrap_or(""), marker_end);
            // More than four columns after the marker means that the item starts with indented
            // code, one column after the marker.
            self.columns
                .push(if text.is_empty() || text_column - marker_end > 4 {
                    marker_end + 1
                } else {
                    text_column
                });
            column = text_column;
            rest = text;
        }
        (column, rest)
    }

    /// Records whether the line that ends with `text` at `column` can be continued by the next.
    pub(super) fn leave_line(&mut self, column: usize, text: &str) {
        let is_indented_code = !self.after_text && column.saturating_sub(self.content_column()) > 3;
        self.after_text = !text.is_empty()
            && !is_indented_code
            && parse_atx_heading(text).is_none()
            && !is_thematic_break(text);
    }
}

#[derive(Clone, Copy)]
pub(super) enum ListMathLine {
    /// The general rule applies: display math opens with at most three leading spaces.
    Default,
    /// Display math opens here, indented relative to a list item rather than to the document.
    NestedOpen(ListNesting),
    /// The line is inside a nested code fence or an expression that began after other text on a
    /// list line, or its delimiter has no partner in its list item. A delimiter that starts this
    /// line does not open a new expression.
    Literal,
}

/// A display delimiter that is open in the text of a list item, after other text on its line or
/// without a block of its own.
#[derive(Clone, Copy)]
struct TextMath {
    delim: DisplayMathDelim,
    /// Whether the delimiter was the last thing on its line.
    ended_line: bool,
    has_body: bool,
}

impl TextMath {
    /// Returns the delimiter that is still open after `text`, given the one that was open before.
    fn after(text: &str, before: Option<Self>) -> Option<Self> {
        let delim = trailing_open_display_delim(text, before.map(|math| math.delim))?;
        let opener = match delim {
            DisplayMathDelim::DoubleDollar => "$$",
            DisplayMathDelim::Bracket => r"\[",
        };
        if let Some(before) = before
            && !text.contains(opener)
        {
            return Some(Self {
                has_body: true,
                ..before
            });
        }
        let ended_line = text.trim_end_matches([' ', '\t']).ends_with(opener);
        Some(Self {
            delim,
            ended_line,
            has_body: !ended_line,
        })
    }

    /// Returns `true` if a delimiter at the start of a line closes this expression rather than
    /// opening the next one. `$$` is ambiguous: directly below another `$$` it is an opener. With
    /// at most three columns of indentation it closes only a `$$` that ended its line, because
    /// text such as `$$ is the PID` is often followed by a real formula there.
    pub(super) fn is_closed_by(self, indent: usize, rest: &str) -> bool {
        match self.delim {
            DisplayMathDelim::Bracket => rest.starts_with(r"\]"),
            DisplayMathDelim::DoubleDollar => {
                rest.starts_with("$$")
                    && self.has_body
                    && (indent > 3 || self.ended_line)
                    && !matches!(
                        parse_display_math_open(rest),
                        Some(DisplayMathOpen::SingleLineClosed { .. })
                    )
            }
        }
    }
}

/// Classifies the lines of list items for display math detection.
///
/// `CommonMark` measures indentation from the content of the enclosing container. The block
/// splitter only looks at document columns, where math in a nested list item is always indented
/// too far to open, so this pass tracks the open list items and applies the "at most three
/// spaces" rule relative to the innermost one.
pub(super) struct ListMathLayout {
    /// One entry per input line, or empty when the input has no display math delimiter.
    pub(super) lines: Vec<ListMathLine>,
    /// First line whose delimiter is text only until more of the message arrives.
    pub(super) undecided_from: Option<usize>,
}

impl ListMathLayout {
    pub(super) fn scan(input: &str, lines: &[LineSpan], is_finished: bool) -> Self {
        if !input.contains("$$") && !input.contains(r"\[") {
            return Self {
                lines: Vec::new(),
                undecided_from: None,
            };
        }

        let mut kinds = vec![ListMathLine::Default; lines.len()];
        let mut items = OpenListItems::default();
        let mut open_in_text: Option<TextMath> = None;
        let mut undecided_from: Option<usize> = None;
        // A `$$` on a line of its own whose item ended before the formula did. The next `$$` at
        // the top level is its other half and must not open a block with the text after it.
        let mut has_unpaired_dollars = false;
        let mut i = 0usize;

        while i < lines.len() {
            let line = lines[i].content(input);
            if is_blank(line) {
                // Inline content cannot continue past a blank line.
                open_in_text = None;
                items.after_text = false;
                i += 1;
                continue;
            }

            let (indent, rest) = indent_columns(line, 0);
            let closes_text = open_in_text.is_some_and(|math| math.is_closed_by(indent, rest));
            if !closes_text {
                let depth = items.columns.len();
                items.enter_line(indent, starts_block(rest));
                if items.columns.len() < depth {
                    open_in_text = None;
                }
            }

            // Top-level fences win over any list state, as they do in the splitter.
            if let Some((fence_char, fence_len, _)) = parse_fence_open(line) {
                open_in_text = None;
                items.after_text = false;
                i += 1;
                while i < lines.len() {
                    let closes = is_fence_close(lines[i].content(input), fence_char, fence_len);
                    i += 1;
                    if closes {
                        break;
                    }
                }
                continue;
            }
            let closes_dollars =
                match_display_math_close(line, DisplayMathDelim::DoubleDollar).is_some();
            let is_other_half = closes_dollars && std::mem::take(&mut has_unpaired_dollars);
            if open_in_text.is_some() {
                let continues_text = parse_display_math_open(rest).is_none()
                    && (!starts_markdown_block(rest) || rest.starts_with('+'));
                if closes_text || continues_text {
                    kinds[i] = ListMathLine::Literal;
                    open_in_text = TextMath::after(rest, open_in_text);
                    items.after_text = true;
                    i += 1;
                    continue;
                }
                open_in_text = None;
            }
            if items.columns.is_empty()
                && let Some(open) = parse_display_math_open(line)
            {
                items.after_text = true;
                i = match open {
                    DisplayMathOpen::SingleLineClosed { .. } => i,
                    DisplayMathOpen::MultiLine { .. } if is_other_half => {
                        kinds[i] = ListMathLine::Literal;
                        i
                    }
                    DisplayMathOpen::MultiLine { delim, .. } => {
                        read_display_math_body(input, lines, i, delim, "", None).last_idx
                    }
                } + 1;
                continue;
            }

            let (column, text) = items.open_items(indent, rest);
            let starts_item = text.len() < rest.len();
            let rest = text;
            if items.columns.is_empty() {
                i += 1;
                continue;
            }
            let content_column = items.content_column();

            if column.saturating_sub(content_column) <= 3 {
                if !starts_item && let Some(open) = parse_display_math_open(rest) {
                    let nesting = ListNesting {
                        indent,
                        content_column,
                    };
                    let verdict = match open {
                        DisplayMathOpen::SingleLineClosed { .. } => {
                            NestedMath::Block { last_idx: i }
                        }
                        DisplayMathOpen::MultiLine {
                            delim,
                            first_line_inner,
                        } => check_nested_math(input, lines, i, delim, first_line_inner, nesting),
                    };
                    let block_end = match verdict {
                        NestedMath::Block { last_idx } => Some(last_idx + 1),
                        NestedMath::Unclosed if !is_finished => Some(lines.len()),
                        _ => None,
                    };
                    if let Some(block_end) = block_end {
                        kinds[i] = ListMathLine::NestedOpen(nesting);
                        items.after_text = true;
                        i = block_end;
                        continue;
                    }
                    match verdict {
                        NestedMath::ItemEnded => {
                            has_unpaired_dollars = closes_dollars && indent <= 3;
                        }
                        NestedMath::Block { .. } | NestedMath::NotMath => {}
                        NestedMath::Unclosed | NestedMath::Undecided => {
                            undecided_from.get_or_insert(i);
                        }
                    }
                    kinds[i] = ListMathLine::Literal;
                }
                // With a content column of three or less the splitter itself sees the closing
                // fence as a top-level fence, so only deeper ones are tracked here.
                if column > 3
                    && let Some((fence_char, fence_len, _)) = parse_fence_open(rest)
                {
                    items.after_text = false;
                    i += 1;
                    while i < lines.len() {
                        let text = lines[i].content(input);
                        let (text_indent, text_rest) = indent_columns(text, 0);
                        if !is_blank(text) && text_indent < content_column {
                            break;
                        }
                        kinds[i] = ListMathLine::Literal;
                        i += 1;
                        if is_fence_close(text_rest, fence_char, fence_len) {
                            break;
                        }
                    }
                    continue;
                }
            }

            open_in_text = TextMath::after(rest, None);
            items.leave_line(column, rest);
            i += 1;
        }

        Self {
            lines: kinds,
            undecided_from,
        }
    }

    pub(super) fn nesting(&self, idx: usize) -> Option<ListNesting> {
        match self.lines.get(idx) {
            Some(ListMathLine::NestedOpen(nesting)) => Some(*nesting),
            _ => None,
        }
    }

    /// Returns the display math opener on line `idx`, whose text is `line`.
    pub(super) fn display_math_open<'a>(
        &self,
        idx: usize,
        line: &'a str,
    ) -> Option<DisplayMathOpen<'a>> {
        match self.lines.get(idx) {
            Some(ListMathLine::Literal) => None,
            Some(ListMathLine::NestedOpen(_)) => parse_display_math_open(trim_indent(line)),
            Some(ListMathLine::Default) | None => parse_display_math_open(line),
        }
    }
}

pub(super) fn trim_indent(line: &str) -> &str {
    line.trim_start_matches([' ', '\t'])
}

const fn next_tab_stop(column: usize) -> usize {
    column + 4 - column % 4
}

/// Measures the indentation of `text`, which starts at `column`, with tab stops of four.
/// Returns the column of the first other character and the text from there on.
pub(super) fn indent_columns(text: &str, mut column: usize) -> (usize, &str) {
    let rest = trim_indent(text);
    for b in text.bytes().take(text.len() - rest.len()) {
        column = if b == b'\t' {
            next_tab_stop(column)
        } else {
            column + 1
        };
    }
    (column, rest)
}

/// Removes up to `max_columns` columns of leading indentation.
pub(super) fn strip_indent_columns(line: &str, max_columns: usize) -> &str {
    let mut column = 0usize;
    let mut stripped = 0usize;
    for b in line.bytes() {
        let next = match b {
            b' ' => column + 1,
            b'\t' => next_tab_stop(column),
            _ => break,
        };
        if next > max_columns {
            break;
        }
        column = next;
        stripped += 1;
    }
    line.get(stripped..).unwrap_or("")
}

/// Returns the length of the list marker (`-`, `1.`, ...) that starts `text`, if there is one.
pub(super) fn list_marker_len(text: &str) -> Option<usize> {
    let ordered = parse_list_marker(text)?;
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    Some(if ordered { digits + 1 } else { 1 })
}

/// Returns the display delimiter that is still open at the end of `text`, given the one that
/// was `open` at its start. Code spans and escaped characters are skipped.
fn trailing_open_display_delim(
    text: &str,
    mut open: Option<DisplayMathDelim>,
) -> Option<DisplayMathDelim> {
    let bytes = text.as_bytes();
    let run_len = |from: usize| bytes[from..].iter().take_while(|&&b| b == b'`').count();
    let mut i = 0usize;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            (b'`', _) if open.is_none() => {
                let ticks = run_len(i);
                i += ticks;
                let mut close = i;
                while close < bytes.len() {
                    let run = run_len(close);
                    if run == ticks {
                        i = close + run;
                        break;
                    }
                    close += run.max(1);
                }
            }
            (b'\\', next) => {
                match (open, next) {
                    (None, Some(b'[')) => open = Some(DisplayMathDelim::Bracket),
                    (Some(DisplayMathDelim::Bracket), Some(b']')) => open = None,
                    _ => {}
                }
                i += 2;
            }
            (b'$', Some(b'$')) => {
                match open {
                    None => open = Some(DisplayMathDelim::DoubleDollar),
                    Some(DisplayMathDelim::DoubleDollar) => open = None,
                    Some(DisplayMathDelim::Bracket) => {}
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    open
}
