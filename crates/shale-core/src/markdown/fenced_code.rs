//! Container-aware extraction of fenced code blocks.
//!
//! [`split_markdown_blocks`](super::split_markdown_blocks) works on a flat list of top-level
//! blocks and must give the same answer when it restarts at a frozen streaming boundary, so
//! it cannot depend on a list that was opened earlier. Artifacts need that context: whether
//! an indented line opens a fence, and how much indentation belongs to the list rather than
//! to the code, both depend on the enclosing list items. This module therefore scans the
//! whole message and tracks list items and blockquotes the way the CommonMark block
//! algorithm does. Raw HTML blocks are not modelled.
//!
//! It departs from CommonMark in one place. There, a line that is not indented enough for its
//! list item ends the fence, but models often write the code, a heredoc body or the closing
//! fence at column 0. Ending the block would cut the file short and make the real closing
//! fence open a new block, so [`resolve_early_exit`] looks for that fence first.

use super::{
    LineSpan, is_blank, is_fence_close, is_thematic_break, parse_atx_heading, parse_fence_open,
    scan_lines,
};

/// Deepest container nesting that is tracked. Further markers are read as text, which keeps
/// the scan linear for hostile input such as thousands of `- ` markers on one line.
const MAX_CONTAINER_DEPTH: usize = 100;

/// Column distance between tab stops (CommonMark §2.2).
const TAB_STOP: usize = 4;

/// Indentation, in columns, from which a line can no longer start a fence or list item.
const CODE_INDENT: usize = 4;

/// Largest indentation, in columns, of a fence line that opens or closes a top-level block.
const MAX_TOP_LEVEL_INDENT: usize = CODE_INDENT - 1;

/// A fenced code block with its container and fence indentation removed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FencedCode<'a> {
    /// Trimmed info string of the opening fence (`""` when absent).
    pub(crate) info: &'a str,
    /// Code text. The final line ending is kept only while the block is still streaming.
    pub(crate) content: String,
    /// `true` once no more text can join the block: its closing fence was seen, or the list
    /// item that holds it ended.
    pub(crate) closed: bool,
    /// Inclusive UTF-8 start byte offset in the input string.
    pub(crate) start: usize,
    /// Exclusive UTF-8 end byte offset in the input string.
    pub(crate) end: usize,
}

/// Returns the fenced code blocks of `input` that are at the top level or inside list items.
///
/// Fences inside blockquotes are recognised, so that they do not disturb their surroundings,
/// but are not returned. `complete` is `false` while more text may arrive, or when the text was
/// cut off, so that a missing closing fence does not mean that the code has ended.
pub(crate) fn extract_fenced_code(input: &str, complete: bool) -> Vec<FencedCode<'_>> {
    let lines = scan_lines(input);
    let mut scanner = Scanner {
        input,
        lines: &lines,
        fence_lines: find_fence_lines(input, &lines),
        complete,
        containers: Vec::new(),
        leaf: Leaf::Other,
        blocks: Vec::new(),
    };
    let mut index = 0usize;
    while let Some(line) = lines.get(index) {
        index = scanner.scan_line(index, line);
    }
    scanner.end_fence();
    scanner.blocks
}

#[derive(Clone, Copy)]
enum Container {
    Blockquote,
    ListItem {
        /// Columns from the parent's content to this item's content.
        content_offset: usize,
        /// `true` until the item has content. An empty item ends at the first blank line.
        empty: bool,
    },
}

struct OpenFence<'a> {
    fence_char: char,
    fence_len: usize,
    /// Indentation of the opening fence relative to its container.
    indent: usize,
    in_blockquote: bool,
    /// Index of the opening fence's line.
    line_index: usize,
    /// Column of the opening fence in its line.
    column: usize,
    /// `true` if the fence also opens a block when list items are ignored, so that its block
    /// reaches to the next bare fence in that reading.
    opens_top_level: bool,
    code: FencedCode<'a>,
}

/// A line that looks like a fence when its containers are ignored.
struct FenceLine {
    line_index: usize,
    column: usize,
    fence_char: char,
    fence_len: usize,
    /// `true` without an info string, as a closing fence must be.
    bare: bool,
}

/// What a line that is not indented enough for the list item of an open fence means.
enum EarlyExit {
    /// The code goes on up to the closing fence on this line.
    ClosedAt(usize),
    /// The code goes on up to the end of the input.
    Unclosed,
    /// The fence ends together with its list item.
    EndsWithItem,
}

/// The innermost open block that holds text.
enum Leaf<'a> {
    /// No open leaf, or one that has no effect on the lines after it.
    Other,
    Paragraph,
    Fence(OpenFence<'a>),
}

struct Scanner<'a, 'lines> {
    input: &'a str,
    lines: &'lines [LineSpan],
    /// Every fence-like line of `lines`, in order.
    fence_lines: Vec<FenceLine>,
    /// `false` if the text may go on after `input`.
    complete: bool,
    containers: Vec<Container>,
    leaf: Leaf<'a>,
    blocks: Vec<FencedCode<'a>>,
}

impl<'a> Scanner<'a, '_> {
    /// Scans the line at `index` and returns the index of the line to scan next.
    fn scan_line(&mut self, index: usize, line: &LineSpan) -> usize {
        let mut cursor = LineCursor::new(line.content(self.input));
        let matched = self.match_containers(&mut cursor);

        if let Leaf::Fence(fence) = &mut self.leaf {
            if matched == self.containers.len() {
                fence.code.end = line.end;
                let (indent, rest) = cursor.peek();
                if indent < CODE_INDENT && is_fence_close(rest, fence.fence_char, fence.fence_len) {
                    fence.code.closed = true;
                    trim_line_ending(&mut fence.code.content);
                    self.end_fence();
                } else {
                    cursor.skip_columns(fence.indent);
                    cursor.append_remaining_to(&mut fence.code.content);
                    let line_ending = self.input.get(line.content_end..line.end);
                    fence.code.content.push_str(line_ending.unwrap_or(""));
                }
                return index + 1;
            }

            // The line left the list item or blockquote that holds the fence.
            let exit = resolve_early_exit(fence, &self.fence_lines, index, self.complete);
            let code_end = match exit {
                EarlyExit::ClosedAt(closing_index) => closing_index,
                EarlyExit::Unclosed => self.lines.len(),
                EarlyExit::EndsWithItem => index,
            };
            if !matches!(exit, EarlyExit::EndsWithItem) {
                let code_lines = self.lines.get(fence.line_index + 1..code_end);
                fence.code.content =
                    dedent_lines(self.input, code_lines.unwrap_or(&[]), fence.column);
            }
            if matches!(exit, EarlyExit::Unclosed) {
                fence.code.end = self.input.len();
                return code_end;
            }
            fence.code.closed = true;
            trim_line_ending(&mut fence.code.content);
            if let EarlyExit::ClosedAt(closing_index) = exit {
                // The list item stays open: the text after the fence may well continue it.
                fence.code.end = self.lines.get(closing_index).map_or(line.end, |l| l.end);
                self.end_fence();
                return closing_index + 1;
            }
            self.end_fence();
        }

        self.open_blocks(index, line, cursor, matched);
        index + 1
    }

    /// Consumes the prefix of every open container that `cursor`'s line continues and returns
    /// how many of them it continues.
    fn match_containers(&self, cursor: &mut LineCursor<'_>) -> usize {
        for (depth, container) in self.containers.iter().enumerate() {
            let (indent, rest) = cursor.peek();
            let continues = match *container {
                Container::Blockquote => cursor.skip_blockquote_marker(),
                Container::ListItem {
                    content_offset,
                    empty,
                } => {
                    let continues = if rest.is_empty() {
                        !empty
                    } else {
                        indent >= content_offset
                    };
                    if continues {
                        cursor.skip_columns(content_offset);
                    }
                    continues
                }
            };
            if !continues {
                return depth;
            }
        }
        self.containers.len()
    }

    /// Opens the containers and the leaf that start on this line, after `matched` containers.
    fn open_blocks(
        &mut self,
        line_index: usize,
        line: &LineSpan,
        mut cursor: LineCursor<'a>,
        mut matched: usize,
    ) {
        // An open paragraph can absorb this line, even one that dropped the paragraph's
        // container prefixes (a lazy continuation line), unless a new block starts.
        let mut continues_paragraph = matches!(self.leaf, Leaf::Paragraph);

        loop {
            let (indent, rest) = cursor.peek();
            if rest.is_empty() {
                self.containers.truncate(matched);
                self.leaf = Leaf::Other;
                return;
            }
            if indent >= CODE_INDENT {
                if !continues_paragraph {
                    self.start_leaf(matched, Leaf::Other);
                }
                return;
            }

            let can_nest = matched < MAX_CONTAINER_DEPTH;
            if can_nest && cursor.skip_blockquote_marker() {
                matched = self.open_container(matched, Container::Blockquote);
                continues_paragraph = false;
                continue;
            }

            if let Some((fence_char, fence_len, _)) = parse_fence_open(rest) {
                let fence_start = line.content_end - rest.len();
                let prefix = self.input.get(line.start..fence_start).unwrap_or("");
                let in_blockquote = self
                    .containers
                    .iter()
                    .take(matched)
                    .any(|container| matches!(container, Container::Blockquote));
                let fence = OpenFence {
                    fence_char,
                    fence_len,
                    indent,
                    in_blockquote,
                    line_index,
                    column: cursor.column + indent,
                    opens_top_level: parse_fence_open(line.content(self.input)).is_some(),
                    code: FencedCode {
                        info: rest.get(fence_len..).unwrap_or("").trim(),
                        content: String::new(),
                        closed: false,
                        // Include plain indentation, but not a list marker on the same line.
                        start: if is_blank(prefix) {
                            line.start
                        } else {
                            fence_start
                        },
                        end: line.end,
                    },
                };
                self.start_leaf(matched, Leaf::Fence(fence));
                return;
            }

            let interrupts_paragraph = continues_paragraph && matched == self.containers.len();
            if parse_atx_heading(rest).is_some()
                || (interrupts_paragraph && is_setext_underline(rest))
                || is_thematic_break(rest)
            {
                self.start_leaf(matched, Leaf::Other);
                return;
            }

            if can_nest && let Some(marker_len) = list_marker_len(rest, interrupts_paragraph) {
                let content_offset = indent + cursor.skip_list_marker(marker_len);
                matched = self.open_container(
                    matched,
                    Container::ListItem {
                        content_offset,
                        empty: true,
                    },
                );
                continues_paragraph = false;
                continue;
            }

            if !continues_paragraph {
                self.start_leaf(matched, Leaf::Paragraph);
            }
            return;
        }
    }

    /// Closes the containers past `matched` and records that the innermost one has content.
    fn close_unmatched(&mut self, matched: usize) {
        self.containers.truncate(matched);
        if let Some(Container::ListItem { empty, .. }) = self.containers.last_mut() {
            *empty = false;
        }
    }

    fn start_leaf(&mut self, matched: usize, leaf: Leaf<'a>) {
        self.close_unmatched(matched);
        self.leaf = leaf;
    }

    fn open_container(&mut self, matched: usize, container: Container) -> usize {
        self.start_leaf(matched, Leaf::Other);
        self.containers.push(container);
        self.containers.len()
    }

    fn end_fence(&mut self) {
        if let Leaf::Fence(fence) = std::mem::replace(&mut self.leaf, Leaf::Other)
            && !fence.in_blockquote
        {
            self.blocks.push(fence.code);
        }
    }
}

/// Finds the lines that look like a fence at any indentation.
fn find_fence_lines(input: &str, lines: &[LineSpan]) -> Vec<FenceLine> {
    lines
        .iter()
        .enumerate()
        .filter_map(|(line_index, line)| {
            let (column, rest) = LineCursor::new(line.content(input)).peek();
            let (fence_char, fence_len, _) = parse_fence_open(rest)?;
            Some(FenceLine {
                line_index,
                column,
                fence_char,
                fence_len,
                bare: is_fence_close(rest, fence_char, fence_len),
            })
        })
        .collect()
}

/// Decides what happens to `fence` at the line `index`, which left the fence's list item.
///
/// The next fence line that could close `fence` tells the cases apart. A bare one is the
/// closing fence, and the code before it was just not indented. One with an info string opens
/// another file, so `fence` was never closed.
fn resolve_early_exit(
    fence: &OpenFence<'_>,
    fence_lines: &[FenceLine],
    index: usize,
    complete: bool,
) -> EarlyExit {
    if fence.in_blockquote {
        return EarlyExit::EndsWithItem;
    }
    // A nested fence is deeper than a top-level one, and so may be its closing fence.
    let max_column = fence.column.max(MAX_TOP_LEVEL_INDENT);
    let first = fence_lines.partition_point(|candidate| candidate.line_index < index);
    let mut following = fence_lines.iter().skip(first).filter(|candidate| {
        candidate.fence_char == fence.fence_char
            && candidate.fence_len >= fence.fence_len
            && candidate.column <= max_column
    });

    // With no code inside the list item, all of the code is at column 0. Ending the block here
    // would leave an empty file, so a fence with an info string counts as part of the code.
    let has_no_code = fence.code.content.trim().is_empty();
    let next = if has_no_code && fence.opens_top_level {
        following.find(|candidate| candidate.bare)
    } else {
        following.next()
    };

    let Some(next) = next else {
        // Text right below the code is more likely a cut off script than prose after a
        // forgotten closing fence, which a blank line normally separates.
        let last_line = fence.code.content.lines().next_back().unwrap_or("");
        return if !complete || has_no_code || !last_line.trim().is_empty() {
            EarlyExit::Unclosed
        } else {
            EarlyExit::EndsWithItem
        };
    };
    if !next.bare {
        return EarlyExit::EndsWithItem;
    }

    // Two bare top-level fences in a row are a block of their own. A nested fence that was
    // never closed must not take the first of them.
    let starts_own_block = !fence.opens_top_level
        && next.column <= MAX_TOP_LEVEL_INDENT
        && fence_lines
            .get(fence_lines.partition_point(|line| line.line_index <= next.line_index))
            .is_some_and(|after| {
                after.bare
                    && after.fence_char == next.fence_char
                    && after.column <= MAX_TOP_LEVEL_INDENT
            });
    if starts_own_block {
        EarlyExit::EndsWithItem
    } else {
        EarlyExit::ClosedAt(next.line_index)
    }
}

/// Joins `lines` without the indentation that all non-blank ones share, up to `max_columns`.
fn dedent_lines(input: &str, lines: &[LineSpan], max_columns: usize) -> String {
    let shared_columns = lines
        .iter()
        .map(|line| LineCursor::new(line.content(input)).peek())
        .filter(|(_, rest)| !rest.is_empty())
        .map(|(indent, _)| indent)
        .fold(max_columns, usize::min);

    let mut code = String::new();
    for line in lines {
        let mut cursor = LineCursor::new(line.content(input));
        cursor.skip_columns(shared_columns);
        cursor.append_remaining_to(&mut code);
        code.push_str(input.get(line.content_end..line.end).unwrap_or(""));
    }
    code
}

/// Reads one line by columns, so that a tab can be partly consumed as indentation.
struct LineCursor<'a> {
    line: &'a str,
    /// Byte offset of the next unread byte.
    offset: usize,
    /// Column of the read position.
    column: usize,
    /// Columns still unread of the tab just before `offset`.
    pending_tab_columns: usize,
}

impl<'a> LineCursor<'a> {
    const fn new(line: &'a str) -> Self {
        Self {
            line,
            offset: 0,
            column: 0,
            pending_tab_columns: 0,
        }
    }

    fn next_byte(&self) -> Option<u8> {
        self.line.as_bytes().get(self.offset).copied()
    }

    /// Returns the width of the whitespace ahead, in columns, and the text after it.
    fn peek(&self) -> (usize, &'a str) {
        let mut column = self.column + self.pending_tab_columns;
        let rest = self.line.get(self.offset..).unwrap_or("");
        let mut whitespace_len = 0usize;
        for byte in rest.bytes() {
            match byte {
                b' ' => column += 1,
                b'\t' => column += TAB_STOP - column % TAB_STOP,
                _ => break,
            }
            whitespace_len += 1;
        }
        (
            column - self.column,
            rest.get(whitespace_len..).unwrap_or(""),
        )
    }

    /// Consumes up to `columns` columns of whitespace and returns how many were consumed.
    fn skip_columns(&mut self, columns: usize) -> usize {
        let mut left = columns;
        while left > 0 {
            if self.pending_tab_columns > 0 {
                let taken = left.min(self.pending_tab_columns);
                self.pending_tab_columns -= taken;
                self.column += taken;
                left -= taken;
                continue;
            }
            match self.next_byte() {
                Some(b' ') => {
                    self.column += 1;
                    left -= 1;
                }
                Some(b'\t') => {
                    self.pending_tab_columns = TAB_STOP - self.column % TAB_STOP;
                }
                _ => break,
            }
            self.offset += 1;
        }
        columns - left
    }

    /// Consumes `> ` with up to three columns of indentation, if it comes next.
    fn skip_blockquote_marker(&mut self) -> bool {
        let (indent, rest) = self.peek();
        if indent >= CODE_INDENT || !rest.starts_with('>') {
            return false;
        }
        self.skip_columns(indent);
        self.offset += 1;
        self.column += 1;
        self.skip_columns(1);
        true
    }

    /// Consumes the indentation, a list marker of `marker_len` bytes and the spacing after it.
    /// Returns the width of the marker and its spacing, in columns.
    fn skip_list_marker(&mut self, marker_len: usize) -> usize {
        let (indent, _) = self.peek();
        self.skip_columns(indent);
        self.offset += marker_len;
        self.column += marker_len;

        let (spacing, rest) = self.peek();
        // With five or more columns the item starts with indented code, and with no text the
        // spacing carries no information. Both count as one column (CommonMark §5.2).
        let spacing = if rest.is_empty() || spacing > CODE_INDENT {
            1
        } else {
            spacing
        };
        self.skip_columns(spacing);
        marker_len + spacing
    }

    /// Appends the unread text, expanding a partly consumed tab to spaces.
    fn append_remaining_to(&self, out: &mut String) {
        out.extend(std::iter::repeat_n(' ', self.pending_tab_columns));
        out.push_str(self.line.get(self.offset..).unwrap_or(""));
    }
}

/// Returns the byte length of the list marker that starts `text`.
fn list_marker_len(text: &str, interrupts_paragraph: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    let marker_len = match *bytes.first()? {
        b'-' | b'*' | b'+' => 1,
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 9 || !matches!(bytes.get(digits), Some(b'.' | b')')) {
                return None;
            }
            // Only a list that starts at 1 may interrupt a paragraph, so that a wrapped line
            // which begins with a number stays prose.
            if interrupts_paragraph && text.get(..digits)?.parse::<u32>() != Ok(1) {
                return None;
            }
            digits + 1
        }
        _ => return None,
    };
    if !matches!(bytes.get(marker_len), None | Some(b' ' | b'\t')) {
        return None;
    }
    // An empty item cannot interrupt a paragraph either.
    if interrupts_paragraph && is_blank(text.get(marker_len..)?) {
        return None;
    }
    Some(marker_len)
}

fn is_setext_underline(text: &str) -> bool {
    let underline = text.trim_end_matches([' ', '\t']);
    !underline.is_empty()
        && (underline.bytes().all(|b| b == b'=') || underline.bytes().all(|b| b == b'-'))
}

fn trim_line_ending(content: &mut String) {
    if content.ends_with('\n') {
        content.pop();
        if content.ends_with('\r') {
            content.pop();
        }
    }
}
