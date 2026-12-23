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

use std::ops::Range;

use serde::{Deserialize, Serialize};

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
/// Unclosed display math and Mermaid fences remain classified as [`RichBlock::MathDisplay`]
/// / [`RichBlock::Mermaid`] with `closed: false` so streaming renderers can show raw source
/// safely until the closing delimiter arrives.
#[must_use]
pub fn split_rich_blocks(input: &str) -> Vec<RichBlock> {
    let lines = scan_lines(input);
    parse_rich_blocks(input, &lines)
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
    let parsed = parse_rich_blocks(input, &lines);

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
                        || parsed
                            .get(idx + 1)
                            .is_some_and(ParsedRichBlock::is_irrevocably_started)
                }
            },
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

struct ParsedRichBlock {
    block: RichBlock,
    first_line_has_newline: bool,
    second_line_has_newline: bool,
    last_line_has_newline: bool,
    followed_by_newline_blank: bool,
    trailing_blank_end: usize,
}

impl ParsedRichBlock {
    const fn is_irrevocably_started(&self) -> bool {
        match &self.block {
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
        if let Some(inner) = strip_unescaped_suffix(trimmed_right, "$$") {
            return Some(DisplayMathOpen::SingleLineClosed {
                inner: inner.trim(),
            });
        }
        // If there is another `$$` mid-line with trailing non-whitespace prose, treat as paragraph.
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
        if let Some(inner) = strip_unescaped_suffix(trimmed_right, r"\]") {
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
    let suffix = match delim {
        DisplayMathDelim::DoubleDollar => "$$",
        DisplayMathDelim::Bracket => r"\]",
    };
    strip_unescaped_suffix(trimmed_right, suffix)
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

/// Reads a multi-line display expression whose opening delimiter is on line `open_idx`.
///
/// Top-level math runs until its closing delimiter or the end of the input. Math nested in a
/// list item also ends where the item ends, so that an unclosed delimiter cannot swallow the
/// items that follow it.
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
            if is_blank(text) {
                body_lines.push("");
                continue;
            }
            if indent_columns(text, 0).0 < nesting.content_column
                && !match_display_math_close(text, delim).is_some_and(is_blank)
            {
                break;
            }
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

/// Position of a display math opener relative to the list item that contains it.
#[derive(Clone, Copy)]
struct ListNesting {
    /// Column of the opening delimiter.
    indent: usize,
    /// Column where the containing item's content starts. A line indented less ends the item.
    content_column: usize,
}

#[derive(Clone, Copy)]
enum ListMathLine {
    /// The general rule applies: display math opens with at most three leading spaces.
    Default,
    /// Display math opens here, indented relative to a list item rather than to the document.
    NestedOpen(ListNesting),
    /// The line is inside a nested code fence, or inside an expression that began after other
    /// text on a list line. A delimiter that starts this line does not open a new expression.
    Literal,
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
}

impl ListMathLayout {
    fn scan(input: &str, lines: &[LineSpan]) -> Self {
        if !input.contains("$$") && !input.contains(r"\[") {
            return Self { lines: Vec::new() };
        }

        let mut kinds = vec![ListMathLine::Default; lines.len()];
        // Content columns of the open list items, outermost first.
        let mut items: Vec<usize> = Vec::new();
        // Delimiter left open by the text of the current list item.
        let mut open_in_text: Option<DisplayMathDelim> = None;
        let mut i = 0usize;

        while i < lines.len() {
            let line = lines[i].content(input);
            if is_blank(line) {
                // Inline content cannot continue past a blank line.
                open_in_text = None;
                i += 1;
                continue;
            }

            let (indent, mut rest) = indent_columns(line, 0);
            while items.last().is_some_and(|&content| content > indent) {
                items.pop();
                open_in_text = None;
            }

            // Top-level fences and math win over any list state, as they do in the splitter.
            if let Some((fence_char, fence_len, _)) = parse_fence_open(line) {
                open_in_text = None;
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
            if open_in_text.is_some() {
                kinds[i] = ListMathLine::Literal;
                open_in_text = trailing_open_display_delim(rest, open_in_text);
                i += 1;
                continue;
            }
            if let Some(open) = parse_display_math_open(line) {
                i = match open {
                    DisplayMathOpen::SingleLineClosed { .. } => i,
                    DisplayMathOpen::MultiLine { delim, .. } => {
                        read_display_math_body(input, lines, i, delim, "", None).last_idx
                    }
                } + 1;
                continue;
            }

            let mut column = indent;
            let mut starts_item = false;
            if !is_thematic_break(rest) {
                while column - items.last().copied().unwrap_or(0) <= 3
                    && let Some(marker_len) = list_marker_len(rest)
                {
                    let marker_end = column + marker_len;
                    let (text_column, text) =
                        indent_columns(rest.get(marker_len..).unwrap_or(""), marker_end);
                    // More than four columns after the marker means that the item starts with
                    // indented code, one column after the marker.
                    let content = if text.is_empty() || text_column - marker_end > 4 {
                        marker_end + 1
                    } else {
                        text_column
                    };
                    items.push(content);
                    column = text_column;
                    rest = text;
                    starts_item = true;
                }
            }

            let Some(&content_column) = items.last() else {
                i += 1;
                continue;
            };

            if column.saturating_sub(content_column) <= 3 {
                if !starts_item && let Some(open) = parse_display_math_open(rest) {
                    let nesting = ListNesting {
                        indent,
                        content_column,
                    };
                    kinds[i] = ListMathLine::NestedOpen(nesting);
                    i = match open {
                        DisplayMathOpen::SingleLineClosed { .. } => i,
                        DisplayMathOpen::MultiLine { delim, .. } => {
                            read_display_math_body(input, lines, i, delim, "", Some(nesting))
                                .last_idx
                        }
                    } + 1;
                    continue;
                }
                // With a content column of three or less the splitter itself sees the closing
                // fence as a top-level fence, so only deeper ones are tracked here.
                if column > 3
                    && let Some((fence_char, fence_len, _)) = parse_fence_open(rest)
                {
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

            open_in_text = trailing_open_display_delim(rest, None);
            i += 1;
        }

        Self { lines: kinds }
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

fn parse_rich_blocks(input: &str, lines: &[LineSpan]) -> Vec<ParsedRichBlock> {
    let list_math = ListMathLayout::scan(input, lines);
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
                // Nested math starts at its delimiter, not at the list indentation, so that the
                // block's own source slice parses as display math without the list around it.
                let math_start = if nesting.is_some() {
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
