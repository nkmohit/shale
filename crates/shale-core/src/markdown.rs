//! Incremental `O(N)` streaming Markdown block splitter.
//!
//! Designed for 120 FPS token streaming in GPUI: [`split_markdown_blocks`] partitions a
//! Markdown document into top-level structural blocks (fenced code blocks, headings,
//! GFM tables, blockquotes, lists, thematic breaks, and paragraphs) in a single linear
//! pass with zero extra crate dependencies.
//!
//! [`split_frozen_and_tail`] identifies the exact UTF-8 byte boundary separating
//! structurally complete, immutable prefix blocks from the active trailing block so the
//! renderer only needs to re-parse and re-layout the active tail during streaming.

use std::borrow::Cow;
use std::ops::Range;

use serde::{Deserialize, Serialize};

mod fenced_code;

pub(crate) use fenced_code::extract_fenced_code;

/// Structural classification of a top-level Markdown block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MarkdownBlockKind {
    /// Fenced code block delimited by `` ``` `` or `~~~`.
    CodeFence {
        /// Optional language tag from the opening fence info string (e.g. `"rust"`).
        language: Option<String>,
        /// Opening fence delimiter character (``'`'`` or `'~'`).
        fence_char: char,
        /// Number of delimiter characters in the opening fence (`>= 3`).
        fence_len: usize,
        /// `true` once a matching closing fence line has been encountered.
        closed: bool,
    },
    /// ATX heading (`#` through `######`).
    Heading {
        /// Heading level in `1..=6`.
        level: u8,
    },
    /// GitHub-Flavored Markdown pipe table (header + delimiter + optional body rows).
    Table {
        /// Number of columns detected in the header and delimiter rows.
        column_count: usize,
        /// Number of body data rows (excluding header and delimiter rows).
        row_count: usize,
    },
    /// Blockquote (`> ...`).
    Blockquote,
    /// Horizontal rule / thematic break (`---`, `***`, `___`).
    ThematicBreak,
    /// Ordered (`1.`) or unordered (`-`, `*`, `+`) list block.
    List {
        /// `true` for ordered lists, `false` for unordered lists.
        ordered: bool,
    },
    /// Prose paragraph.
    Paragraph,
}

/// A top-level Markdown block referencing a UTF-8 byte range in the source text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownBlock {
    /// Structural classification of the block.
    pub kind: MarkdownBlockKind,
    /// Inclusive UTF-8 start byte offset in the input string.
    pub start: usize,
    /// Exclusive UTF-8 end byte offset in the input string.
    pub end: usize,
}

impl MarkdownBlock {
    /// Returns the source slice covered by this block, or `""` if out of bounds.
    #[must_use]
    pub fn as_str<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.start..self.end).unwrap_or("")
    }

    /// Returns the half-open byte range `start..end`.
    #[must_use]
    pub const fn byte_range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// Splits `input` into ordered top-level [`MarkdownBlock`] spans in `O(N)` time.
///
/// Unclosed code fences remain classified as [`MarkdownBlockKind::CodeFence`] with
/// `closed: false` through the end of `input` so streaming renderers keep code blocks
/// framed without layout jumps.
#[must_use]
pub fn split_markdown_blocks(input: &str) -> Vec<MarkdownBlock> {
    let lines = scan_lines(input);
    parse_blocks(input, &lines)
        .into_iter()
        .map(|pb| pb.block)
        .collect()
}

/// Splits `input` into `(frozen_byte_offset, active_tail)`.
///
/// Every block within `&input[..frozen_byte_offset]` is structurally complete and
/// immutable under any future suffix appended to `input`. During streaming, callers can
/// cache rendered output for `&input[..frozen_byte_offset]` and re-render only
/// `active_tail`.
///
/// Guarantees:
/// - `frozen_byte_offset` is always a valid UTF-8 character boundary in `input`.
/// - `active_tail == &input[frozen_byte_offset..]`.
/// - Monotonicity: appending any characters to `input` never decreases `frozen_byte_offset`.
#[must_use]
pub fn split_frozen_and_tail(input: &str) -> (usize, &str) {
    if input.is_empty() {
        return (0, input);
    }
    let lines = scan_lines(input);
    let parsed = parse_blocks(input, &lines);

    if parsed.is_empty() {
        // Freeze only newline-terminated leading blank lines; leave a partial trailing
        // whitespace line in the active tail because non-whitespace chars may follow it.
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

    // Any lines preceding the first block are complete newline-terminated blank lines
    // and therefore remain immutable once the first block starts on a later line.
    let mut frozen_end = parsed[0].block.start;
    for (idx, pb) in parsed.iter().enumerate() {
        let finalized = match pb.block.kind {
            MarkdownBlockKind::CodeFence { closed, .. } => closed && pb.last_line_has_newline,
            MarkdownBlockKind::Heading { .. } | MarkdownBlockKind::ThematicBreak => {
                pb.last_line_has_newline
            }
            MarkdownBlockKind::Paragraph
            | MarkdownBlockKind::Table { .. }
            | MarkdownBlockKind::Blockquote
            | MarkdownBlockKind::List { .. } => {
                pb.followed_by_newline_blank
                    || parsed
                        .get(idx + 1)
                        .is_some_and(ParsedBlock::is_irrevocably_started)
            }
        };

        if finalized {
            frozen_end = pb.trailing_blank_end;
        } else {
            break;
        }
    }

    let tail = input.get(frozen_end..).unwrap_or("");
    (frozen_end, tail)
}

#[derive(Clone, Copy)]
struct LineSpan {
    start: usize,
    end: usize,
    content_end: usize,
    has_newline: bool,
}

impl LineSpan {
    fn content<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.start..self.content_end).unwrap_or("")
    }
}

struct ParsedBlock {
    block: MarkdownBlock,
    first_line_has_newline: bool,
    second_line_has_newline: bool,
    last_line_has_newline: bool,
    followed_by_newline_blank: bool,
    trailing_blank_end: usize,
}

impl ParsedBlock {
    /// Returns `true` when this block's opening structure is newline-terminated and
    /// therefore cannot dissolve back into a preceding block when more bytes arrive.
    const fn is_irrevocably_started(&self) -> bool {
        match self.block.kind {
            MarkdownBlockKind::Table { .. } => self.second_line_has_newline,
            _ => self.first_line_has_newline,
        }
    }
}

fn scan_lines(input: &str) -> Vec<LineSpan> {
    if input.is_empty() {
        return Vec::new();
    }
    let bytes = input.as_bytes();
    let mut lines = Vec::with_capacity((bytes.len() / 48).clamp(4, 1024));
    let mut start = 0usize;

    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let end = idx + 1;
            let content_end = if idx > start && bytes[idx - 1] == b'\r' {
                idx - 1
            } else {
                idx
            };
            lines.push(LineSpan {
                start,
                end,
                content_end,
                has_newline: true,
            });
            start = end;
        }
    }

    if start < bytes.len() {
        let content_end = if bytes[bytes.len() - 1] == b'\r' {
            bytes.len() - 1
        } else {
            bytes.len()
        };
        lines.push(LineSpan {
            start,
            end: bytes.len(),
            content_end,
            has_newline: false,
        });
    }

    lines
}

fn parse_blocks(input: &str, lines: &[LineSpan]) -> Vec<ParsedBlock> {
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

        let (kind, end_idx, second_line_has_newline) =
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
                (
                    MarkdownBlockKind::CodeFence {
                        language,
                        fence_char,
                        fence_len,
                        closed,
                    },
                    last_idx,
                    lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                )
            } else if let Some(level) = parse_atx_heading(line_text) {
                (MarkdownBlockKind::Heading { level }, i, false)
            } else if is_thematic_break(line_text) {
                (MarkdownBlockKind::ThematicBreak, i, false)
            } else if is_blockquote(line_text) {
                let mut j = i + 1;
                while j < n && is_blockquote(lines[j].content(input)) {
                    j += 1;
                }
                (
                    MarkdownBlockKind::Blockquote,
                    j - 1,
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
                (
                    MarkdownBlockKind::Table {
                        column_count,
                        row_count,
                    },
                    j - 1,
                    delim_has_newline,
                )
            } else if let Some(ordered) = parse_list_marker(line_text) {
                let mut j = i + 1;
                while j < n {
                    let next_text = lines[j].content(input);
                    if is_blank(next_text)
                        || parse_fence_open(next_text).is_some()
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
                    // Indented continuation line (at least 2 leading spaces or a tab).
                    if starts_with_list_indent(next_text) {
                        j += 1;
                    } else {
                        break;
                    }
                }
                (
                    MarkdownBlockKind::List { ordered },
                    j - 1,
                    lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                )
            } else {
                // Prose paragraph: consume lines until blank line or interrupting block.
                let mut j = i + 1;
                while j < n {
                    let next_text = lines[j].content(input);
                    if is_blank(next_text)
                        || parse_fence_open(next_text).is_some()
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
                (
                    MarkdownBlockKind::Paragraph,
                    j - 1,
                    lines.get(start_idx + 1).is_some_and(|l| l.has_newline),
                )
            };

        let block_end = lines[end_idx].end;
        let last_line_has_newline = lines[end_idx].has_newline;

        // Inspect blank lines immediately following this block to compute freeze metadata.
        let mut blank_cursor = end_idx + 1;
        let mut followed_by_newline_blank = false;
        let mut trailing_blank_end = block_end;
        while blank_cursor < n && is_blank(lines[blank_cursor].content(input)) {
            if lines[blank_cursor].has_newline {
                followed_by_newline_blank = true;
                trailing_blank_end = lines[blank_cursor].end;
                blank_cursor += 1;
            } else {
                // Whitespace-only line without a newline yet: leave it in the active tail.
                break;
            }
        }

        out.push(ParsedBlock {
            block: MarkdownBlock {
                kind,
                start: block_start,
                end: block_end,
            },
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

fn leading_spaces(line: &str) -> (usize, &str) {
    let bytes = line.as_bytes();
    let mut count = 0usize;
    while count < bytes.len() && bytes[count] == b' ' {
        count += 1;
    }
    (count, line.get(count..).unwrap_or(""))
}

fn is_blank(line: &str) -> bool {
    line.bytes().all(|b| b == b' ' || b == b'\t')
}

fn starts_with_list_indent(line: &str) -> bool {
    let bytes = line.as_bytes();
    bytes.starts_with(b"  ") || bytes.first() == Some(&b'\t')
}

fn parse_fence_open(line: &str) -> Option<(char, usize, Option<String>)> {
    let (spaces, rest) = leading_spaces(line);
    if spaces > 3 {
        return None;
    }
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let mut len = 0usize;
    while len < bytes.len() && bytes[len] == first {
        len += 1;
    }
    if len < 3 {
        return None;
    }
    let info = rest.get(len..).unwrap_or("");
    // CommonMark: backtick fence info strings cannot contain backticks.
    if first == b'`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    let language = info
        .trim()
        .split_ascii_whitespace()
        .next()
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    Some((char::from(first), len, language))
}

fn is_fence_close(line: &str, fence_char: char, min_len: usize) -> bool {
    let (spaces, rest) = leading_spaces(line);
    if spaces > 3 {
        return false;
    }
    let target = fence_char as u8;
    let bytes = rest.as_bytes();
    let mut count = 0usize;
    while count < bytes.len() && bytes[count] == target {
        count += 1;
    }
    if count < min_len {
        return false;
    }
    bytes[count..].iter().all(|&b| b == b' ' || b == b'\t')
}

fn parse_atx_heading(line: &str) -> Option<u8> {
    let (spaces, rest) = leading_spaces(line);
    if spaces > 3 {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut hashes = 0usize;
    while hashes < bytes.len() && bytes[hashes] == b'#' {
        hashes += 1;
        if hashes > 6 {
            return None;
        }
    }
    if hashes == 0 {
        return None;
    }
    match bytes.get(hashes) {
        None | Some(b' ' | b'\t') => Some(hashes as u8),
        Some(_) => None,
    }
}

fn is_thematic_break(line: &str) -> bool {
    let (spaces, rest) = leading_spaces(line);
    if spaces > 3 {
        return false;
    }
    let bytes = rest.as_bytes();
    let Some(&marker) = bytes.first() else {
        return false;
    };
    if marker != b'-' && marker != b'*' && marker != b'_' {
        return false;
    }
    let mut count = 0usize;
    for &b in bytes {
        if b == marker {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

fn is_blockquote(line: &str) -> bool {
    let (spaces, rest) = leading_spaces(line);
    spaces <= 3 && rest.as_bytes().first() == Some(&b'>')
}

fn parse_list_marker(line: &str) -> Option<bool> {
    let (spaces, rest) = leading_spaces(line);
    if spaces > 3 {
        return None;
    }
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if matches!(first, b'-' | b'*' | b'+') {
        if matches!(bytes.get(1), Some(b' ' | b'\t')) {
            return Some(false);
        }
        return None;
    }
    if first.is_ascii_digit() {
        let mut digits = 0usize;
        while digits < bytes.len() && bytes[digits].is_ascii_digit() {
            digits += 1;
            if digits > 9 {
                return None;
            }
        }
        if matches!(bytes.get(digits), Some(b'.' | b')'))
            && matches!(bytes.get(digits + 1), Some(b' ' | b'\t'))
        {
            return Some(true);
        }
    }
    None
}

fn starts_table(input: &str, lines: &[LineSpan], idx: usize) -> Option<usize> {
    let header_line = lines.get(idx)?;
    let delim_line = lines.get(idx + 1)?;
    let header_cols = parse_table_header_columns(header_line.content(input))?;
    let delim_cols = parse_table_delimiter_columns(delim_line.content(input))?;
    if header_cols == delim_cols && header_cols >= 1 {
        Some(header_cols)
    } else {
        None
    }
}

fn strip_outer_pipes(trimmed: &str) -> &str {
    let without_leading = trimmed.strip_prefix('|').unwrap_or(trimmed);
    if let Some(prefix) = without_leading.strip_suffix('|') {
        // Only strip trailing pipe if it is not escaped by an odd run of backslashes.
        let trailing_backslashes = prefix.bytes().rev().take_while(|&b| b == b'\\').count();
        if trailing_backslashes % 2 == 0 {
            return prefix;
        }
    }
    without_leading
}

fn parse_table_header_columns(line: &str) -> Option<usize> {
    let (spaces, _) = leading_spaces(line);
    if spaces > 3 || !line.as_bytes().contains(&b'|') {
        return None;
    }
    let trimmed = line.trim_matches(|c| c == ' ' || c == '\t');
    let inner = strip_outer_pipes(trimmed);
    let mut cols = 1usize;
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            cols += 1;
        }
        i += 1;
    }
    Some(cols)
}

fn parse_table_delimiter_columns(line: &str) -> Option<usize> {
    let (spaces, _) = leading_spaces(line);
    if spaces > 3 || !line.as_bytes().contains(&b'|') {
        return None;
    }
    let trimmed = line.trim_matches(|c| c == ' ' || c == '\t');
    let inner = strip_outer_pipes(trimmed);
    let mut cols = 0usize;
    for cell in inner.split('|') {
        let cell = cell.trim_matches(|c| c == ' ' || c == '\t');
        if cell.is_empty() {
            return None;
        }
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        if cell.is_empty() || !cell.bytes().all(|b| b == b'-') {
            return None;
        }
        cols += 1;
    }
    if cols > 0 { Some(cols) } else { None }
}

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
    block: RichBlock,
    /// Display math nested in a list item. Later text can still turn it back into list text
    /// until it is closed.
    is_nested_math: bool,
    first_line_has_newline: bool,
    second_line_has_newline: bool,
    last_line_has_newline: bool,
    followed_by_newline_blank: bool,
    trailing_blank_end: usize,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum DisplayMathDelim {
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

enum DisplayMathOpen<'a> {
    SingleLineClosed {
        inner: &'a str,
    },
    MultiLine {
        delim: DisplayMathDelim,
        first_line_inner: &'a str,
    },
}

fn parse_display_math_open(line: &str) -> Option<DisplayMathOpen<'_>> {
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

fn match_display_math_close(line: &str, delim: DisplayMathDelim) -> Option<&str> {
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

struct DisplayMathBody {
    source: String,
    closed: bool,
    last_idx: usize,
}

/// Reads a multi-line display expression whose opening delimiter is on line `open_idx`, up to its
/// closing delimiter or the end of the input.
///
/// For math in a list item, [`check_nested_math`] has already made sure that all lines up to there
/// are inside the item.
fn read_display_math_body(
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
enum NestedMath {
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
fn check_nested_math(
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

/// Position of a display math opener relative to the list item that contains it.
#[derive(Clone, Copy)]
struct ListNesting {
    /// Column of the opening delimiter.
    indent: usize,
    /// Column where the containing item's content starts. A line indented less ends the item.
    content_column: usize,
}

/// Returns `true` if `rest`, a line without its indentation, starts a block and therefore cannot
/// continue the paragraph above it.
fn starts_block(rest: &str) -> bool {
    starts_markdown_block(rest) || parse_display_math_open(rest).is_some()
}

/// Like [`starts_block`], for lines whose display math delimiters are known to be text.
fn starts_markdown_block(rest: &str) -> bool {
    parse_list_marker(rest).is_some()
        || parse_fence_open(rest).is_some()
        || parse_atx_heading(rest).is_some()
        || is_thematic_break(rest)
        || is_blockquote(rest)
}

/// The list items that are open at a line, tracked by the columns where their content starts.
#[derive(Debug, Clone, Default)]
struct OpenListItems {
    /// Content columns, outermost first.
    columns: Vec<usize>,
    /// Whether the previous line was paragraph text, which the next line may continue.
    after_text: bool,
}

impl OpenListItems {
    fn content_column(&self) -> usize {
        self.columns.last().copied().unwrap_or(0)
    }

    /// Closes the items that end before a non-blank line. Returns `true` if the line is indented
    /// less than its item but continues the item's paragraph, which leaves the item open.
    fn enter_line(&mut self, indent: usize, starts_block: bool) -> bool {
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
    fn open_items<'a>(&mut self, indent: usize, mut rest: &'a str) -> (usize, &'a str) {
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
    fn leave_line(&mut self, column: usize, text: &str) {
        let is_indented_code = !self.after_text && column.saturating_sub(self.content_column()) > 3;
        self.after_text = !text.is_empty()
            && !is_indented_code
            && parse_atx_heading(text).is_none()
            && !is_thematic_break(text);
    }
}

#[derive(Clone, Copy)]
enum ListMathLine {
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
    fn is_closed_by(self, indent: usize, rest: &str) -> bool {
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
struct ListMathLayout {
    /// One entry per input line, or empty when the input has no display math delimiter.
    lines: Vec<ListMathLine>,
    /// First line whose delimiter is text only until more of the message arrives.
    undecided_from: Option<usize>,
}

impl ListMathLayout {
    fn scan(input: &str, lines: &[LineSpan], is_finished: bool) -> Self {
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

    fn nesting(&self, idx: usize) -> Option<ListNesting> {
        match self.lines.get(idx) {
            Some(ListMathLine::NestedOpen(nesting)) => Some(*nesting),
            _ => None,
        }
    }

    /// Returns the display math opener on line `idx`, whose text is `line`.
    fn display_math_open<'a>(&self, idx: usize, line: &'a str) -> Option<DisplayMathOpen<'a>> {
        match self.lines.get(idx) {
            Some(ListMathLine::Literal) => None,
            Some(ListMathLine::NestedOpen(_)) => parse_display_math_open(trim_indent(line)),
            Some(ListMathLine::Default) | None => parse_display_math_open(line),
        }
    }
}

fn trim_indent(line: &str) -> &str {
    line.trim_start_matches([' ', '\t'])
}

const fn next_tab_stop(column: usize) -> usize {
    column + 4 - column % 4
}

/// Measures the indentation of `text`, which starts at `column`, with tab stops of four.
/// Returns the column of the first other character and the text from there on.
fn indent_columns(text: &str, mut column: usize) -> (usize, &str) {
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
fn strip_indent_columns(line: &str, max_columns: usize) -> &str {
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
fn list_marker_len(text: &str) -> Option<usize> {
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
enum Container {
    /// Columns from the edge of the enclosing container to the item's text.
    Item(usize),
    Quote,
}

/// The unread part of a line and where it starts.
#[derive(Clone, Copy)]
struct LineCursor<'a> {
    /// Column where the text of the innermost entered container starts.
    base: usize,
    /// Column of the first character of `rest`.
    column: usize,
    /// The text without its indentation.
    rest: &'a str,
}

impl<'a> LineCursor<'a> {
    fn new(line: &'a str) -> Self {
        let (column, rest) = indent_columns(line, 0);
        Self {
            base: 0,
            column,
            rest,
        }
    }

    /// Indentation of the text within its container.
    const fn indent(self) -> usize {
        self.column.saturating_sub(self.base)
    }

    /// Returns the cursor behind the quote marker that starts the text, if there is one.
    fn enter_quote(self) -> Option<Self> {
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
    fn enter(self, container: Container) -> Option<Self> {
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
    fn open(self, after_text: bool) -> Option<(Container, Self)> {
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

/// Prepares the Markdown of successive [`RichBlock`]s for being parsed apart from the list items
/// that contain them.
///
/// A card (display math or a diagram) splits its list. The text after it is still indented for
/// its list item, so parsed on its own it would become an indented code block. This tracks the
/// open list items through a message and removes the indentation that belongs to items that
/// started before the split. Lines keep their nesting relative to each other, and code that is
/// indented inside its item stays code.
#[derive(Debug, Clone, Default)]
pub struct ListTextDedenter {
    /// Whether every block is parsed on its own, and not only the text after a card.
    each_block_alone: bool,
    items: OpenListItems,
    /// How many of the open items started before the current split.
    outer: usize,
    /// Columns to remove while `outer` is not zero.
    shift: usize,
    /// Code fence that is open inside a list item, as its character and length.
    fence: Option<(char, usize)>,
    /// Whether the next line is the first one after a split.
    after_split: bool,
    previous_end: usize,
}

impl ListTextDedenter {
    /// Creates a dedenter for text that is parsed in one piece between two cards.
    #[must_use]
    pub fn between_cards() -> Self {
        Self::default()
    }

    /// Creates a dedenter for blocks that are each parsed on their own.
    #[must_use]
    pub fn for_single_blocks() -> Self {
        Self {
            each_block_alone: true,
            ..Self::default()
        }
    }

    /// Returns `markdown` without the indentation of list items that it is parsed apart from.
    ///
    /// Must be called for every block of `input` in order, cards included. `markdown` is the
    /// source of `block`, or that source with its inline math already rendered.
    pub fn dedent<'a>(
        &mut self,
        input: &str,
        block: &RichBlock,
        markdown: &'a str,
    ) -> Cow<'a, str> {
        let range = block.byte_range();
        let before = input.get(..range.start).unwrap_or("");
        // Only nested math starts after the indentation of its line.
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        if line_start != self.previous_end {
            self.items.after_text = false;
        }
        self.previous_end = range.end;
        let first_line = input.get(line_start..).and_then(|rest| rest.lines().next());
        let (indent, _) = indent_columns(first_line.unwrap_or(""), 0);

        if self.each_block_alone {
            self.split();
        }
        match block {
            RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. } => {
                self.close_items(indent, true);
                self.fence = None;
                self.split();
                // Text directly below a formula continues its paragraph; a fence ends it.
                self.items.after_text = matches!(block, RichBlock::MathDisplay { .. });
                Cow::Borrowed(markdown)
            }
            RichBlock::Markdown(MarkdownBlock {
                kind: MarkdownBlockKind::CodeFence { .. },
                ..
            }) => {
                self.close_items(indent, true);
                self.items.after_text = false;
                self.after_split = false;
                if self.items.columns.len() == self.outer {
                    self.shift = self.shift.min(self.outer_column());
                }
                if self.shift == 0 {
                    return Cow::Borrowed(markdown);
                }
                let lines = markdown.split_inclusive('\n');
                Cow::Owned(
                    lines
                        .map(|line| strip_indent_columns(line, self.shift))
                        .collect(),
                )
            }
            RichBlock::Markdown(_) => {
                let is_changed = self.outer > 0;
                let mut out = String::new();
                for line in markdown.split_inclusive('\n') {
                    let new_indent = self.next_line(line.trim_end_matches(['\r', '\n']));
                    if !is_changed {
                        continue;
                    }
                    if let Some(new_indent) = new_indent {
                        // Rebuilt from spaces because a tab can straddle the removed columns.
                        out.extend(std::iter::repeat_n(' ', new_indent));
                        out.push_str(trim_indent(line));
                    } else {
                        out.push_str(line);
                    }
                }
                if is_changed {
                    Cow::Owned(out)
                } else {
                    Cow::Borrowed(markdown)
                }
            }
        }
    }

    /// Content column of the innermost item that started before the split.
    fn outer_column(&self) -> usize {
        self.outer
            .checked_sub(1)
            .and_then(|idx| self.items.columns.get(idx))
            .copied()
            .unwrap_or(0)
    }

    fn split(&mut self) {
        self.outer = self.items.columns.len();
        self.shift = self.outer_column();
        self.after_split = true;
    }

    /// Closes the items that end before a line. Returns `true` for a lazy continuation line.
    fn close_items(&mut self, indent: usize, starts_block: bool) -> bool {
        let depth = self.items.columns.len();
        let is_lazy = self.items.enter_line(indent, starts_block);
        if self.items.columns.len() < depth {
            self.fence = None;
            self.outer = self.outer.min(self.items.columns.len());
            if self.outer == 0 {
                self.shift = 0;
            }
        }
        is_lazy
    }

    /// Advances past one line and returns its new indentation, or `None` to keep it as it is.
    fn next_line(&mut self, line: &str) -> Option<usize> {
        if is_blank(line) {
            self.items.after_text = false;
            return None;
        }
        let (indent, rest) = indent_columns(line, 0);
        // A delimiter in here is text, or it would have been a card.
        let is_lazy = self.close_items(indent, starts_markdown_block(rest));
        let is_first = std::mem::take(&mut self.after_split);
        let base = self.items.content_column();
        let is_outer_line = self.items.columns.len() == self.outer;

        if let Some((fence_char, fence_len)) = self.fence {
            if indent - base <= 3 && is_fence_close(rest, fence_char, fence_len) {
                self.fence = None;
            }
            return (self.outer > 0).then(|| indent.saturating_sub(self.shift));
        }

        let continues_text = self.items.after_text;
        let (column, text) = if is_lazy {
            (indent, rest)
        } else {
            self.items.open_items(indent, rest)
        };
        let starts_item = text.len() < rest.len();
        self.items.leave_line(column, text);
        let is_near = column.saturating_sub(self.items.content_column()) <= 3;
        if is_near && let Some((fence_char, fence_len, _)) = parse_fence_open(text) {
            self.fence = Some((fence_char, fence_len));
            self.items.after_text = false;
        }

        if self.outer == 0 {
            return None;
        }
        if is_outer_line && !is_lazy {
            // Items that follow the split become the outermost ones, so they start further left
            // than the text of the item that they are in.
            self.shift = self.shift.min(if starts_item { indent } else { base });
        }
        let is_plain_text = !starts_item && self.fence.is_none();
        let continues_split_text = is_first && continues_text;
        if is_plain_text && (is_lazy || (is_outer_line && (is_near || continues_split_text))) {
            return Some(0);
        }
        Some(indent.saturating_sub(self.shift))
    }
}
