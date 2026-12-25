//! Container-aware extraction of fenced code blocks.
//!
//! [`split_markdown_blocks`](super::split_markdown_blocks) works on a flat list of top-level
//! blocks and must give the same answer when it restarts at a frozen streaming boundary, so
//! it cannot depend on a list that was opened earlier. Artifacts need that context: whether
//! an indented line opens a fence, and how much indentation belongs to the list rather than
//! to the code, both depend on the enclosing list items. This module therefore reads the
//! whole message once from top to bottom, with the state of the CommonMark block algorithm:
//! the open list items and blockquotes, and at most one open fence. Nothing searches forward.
//! Raw HTML blocks are not modelled.
//!
//! # Exceptions
//!
//! Models indent code carelessly, and the code is saved to files. These are all the places
//! where the scanner departs from CommonMark:
//!
//! - **Mentioned fence** ([`is_fence_mention`]): a list item whose text starts with a fence and
//!   goes on as prose opens nothing. Example: `` - ~~~ is one of them ``.
//! - **Unindented file** ([`OpenFence::ignores_items`]): a top-level fence whose first code line
//!   already left the list item runs to the next bare fence. Example: `` ```py:a.py `` indented
//!   for step 1, with all of its code at column 0.
//! - **Kept fence** ([`KeptFence`]): where CommonMark ends a fence without a proper closing fence,
//!   its code may still go on, so the scanner keeps the fence and reads on in both ways. The
//!   first line that settles it decides. Example: a heredoc body at column 0 in a step.
//! - **Top-level file** ([`Scanner::make_way_for_top_level_file`]): a fence with an info string that
//!   opens a block when lists are ignored ends a kept fence, and an open bare fence before it.
//!   Example: a file after a stray `` ``` ``.
//! - **Shared indentation** ([`Scanner::dedent_lines`]): only the indentation that all code lines
//!   have in common is removed, because removing more changes the code.
//!
//! A "top-level" fence is one that also opens a block when lists are ignored: at most three
//! columns deep and not on the line of a list marker.

use super::blocks::{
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
    let mut scanner = Scanner::new(input);
    scanner.scan(complete);
    scanner.blocks
}

/// Returns the contents of the last non-empty fenced code block in `input`, if any.
///
/// `complete` is `false` while more text may arrive or when the reply ended early, so an
/// unclosed trailing fence is still returned.
#[must_use]
pub fn last_fenced_code_block(input: &str, complete: bool) -> Option<String> {
    extract_fenced_code(input, complete)
        .into_iter()
        .rev()
        .find(|block| !block.content.trim().is_empty())
        .map(|block| block.content)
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
    in_blockquote: bool,
    /// Index of the opening fence's line.
    line_index: usize,
    /// Column of the opening fence in its line.
    column: usize,
    /// `true` if the fence also opens a block when list items are ignored.
    opens_top_level: bool,
    /// `true` once a line that is not blank belongs to the code.
    has_code: bool,
    /// `true` once the code turned out not to be indented for the list item. From then on only
    /// a bare fence at most three columns deep ends the block.
    ignores_items: bool,
    /// `true` while a deeper fence with an info string is open inside the code, as in a
    /// Markdown file. The next deeper bare fence closes that one.
    inner_fence_open: bool,
    /// Trimmed info string of the opening fence.
    info: &'a str,
    /// UTF-8 byte offset at which the block starts.
    start: usize,
}

impl OpenFence<'_> {
    /// Returns `true` if `text`, a line without its indentation, starts with a fence that is long
    /// enough to close this one. It may have an info string.
    fn matches_fence(&self, text: &str) -> bool {
        parse_fence_open(text).is_some_and(|(fence_char, len, _)| {
            fence_char == self.fence_char && len >= self.fence_len
        })
    }

    fn is_closed_by(&self, text: &str) -> bool {
        is_fence_close(text, self.fence_char, self.fence_len)
    }
}

/// Where the code and the block of a fence end, as line indices that are not included.
#[derive(Clone, Copy)]
struct BlockEnd {
    code: usize,
    block: usize,
}

impl BlockEnd {
    /// The block ends before the line `index`, without a closing fence.
    const fn before(index: usize) -> Self {
        Self {
            code: index,
            block: index,
        }
    }

    /// The line `index` is the closing fence.
    const fn closed_by(index: usize) -> Self {
        Self {
            code: index,
            block: index + 1,
        }
    }
}

/// A fence that CommonMark ended although its closing fence may still come: its list item ended,
/// or a bare fence came that is too deep to close a top-level block.
///
/// While it is kept, the lines after it are also read as if it had ended. A later line decides:
///
/// - A bare fence at its depth closes it. The blocks found in between were part of its code.
///   Example: the `` ``` `` after a heredoc body at column 0.
/// - A fence of the same length with an info string opens the next file, so this one ended early.
///   Example: `` ```sh:b.sh `` in step 2 when step 1 was never closed.
/// - A fence that is not top-level is given up at a blank line or at any other fence. Ignoring
///   lists does not find it either, so it must not put the files after it at risk.
///   Example: `` - ~~~ `` followed by other bullets.
struct KeptFence<'a> {
    fence: OpenFence<'a>,
    early_end: BlockEnd,
    /// `true` if text follows the code without a blank line. At the end of the reply, that is
    /// more likely a cut off script than prose after a forgotten closing fence.
    text_runs_on: bool,
    /// Number of blocks found before the fence.
    blocks_before: usize,
    /// The containers of the fence, which are open again after its closing fence.
    containers: Vec<Container>,
}

/// Follows the fences of a message in the reading that ignores lists, which is how
/// [`split_markdown_blocks`](super::split_markdown_blocks) pairs them.
#[derive(Default)]
struct TopLevelFences {
    /// Character and length of the open fence.
    open: Option<(char, usize)>,
}

impl TopLevelFences {
    /// Reads the next line and returns `true` if it opens a fence with an info string.
    fn opens_file(&mut self, line: &str) -> bool {
        if let Some((fence_char, fence_len)) = self.open {
            if is_fence_close(line, fence_char, fence_len) {
                self.open = None;
            }
            return false;
        }
        let Some((fence_char, fence_len, _)) = parse_fence_open(line) else {
            return false;
        };
        self.open = Some((fence_char, fence_len));
        !is_fence_close(line, fence_char, fence_len)
    }
}

/// The innermost open block that holds text.
enum Leaf<'a> {
    /// No open leaf, or one that has no effect on the lines after it.
    Other,
    Paragraph,
    Fence(OpenFence<'a>),
}

struct Scanner<'a> {
    input: &'a str,
    lines: Vec<LineSpan>,
    containers: Vec<Container>,
    leaf: Leaf<'a>,
    /// At most one fence is kept. Fences found while it is kept follow CommonMark.
    kept: Option<KeptFence<'a>>,
    top_level: TopLevelFences,
    /// `true` if the line before the current one is blank.
    after_blank_line: bool,
    blocks: Vec<FencedCode<'a>>,
    /// How many times the text of a line was read.
    #[cfg(test)]
    line_reads: std::cell::Cell<usize>,
}

impl<'a> Scanner<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            lines: scan_lines(input),
            containers: Vec::new(),
            leaf: Leaf::Other,
            kept: None,
            top_level: TopLevelFences::default(),
            after_blank_line: false,
            blocks: Vec::new(),
            #[cfg(test)]
            line_reads: std::cell::Cell::new(0),
        }
    }

    /// Returns the text of `line`. Every read of a line goes through here.
    fn text(&self, line: &LineSpan) -> &'a str {
        #[cfg(test)]
        self.line_reads.set(self.line_reads.get() + 1);
        line.content(self.input)
    }

    fn scan(&mut self, complete: bool) {
        for index in 0..self.lines.len() {
            if let Some(&line) = self.lines.get(index) {
                let text = self.text(&line);
                self.scan_line(index, &line, text);
                self.after_blank_line = is_blank(text);
            }
        }

        let unclosed = BlockEnd::before(self.lines.len());
        if complete && self.kept.as_ref().is_some_and(|kept| !kept.text_runs_on) {
            self.end_kept_fence_early();
        } else if let Some(kept) = self.kept.take() {
            self.blocks.truncate(kept.blocks_before);
            self.leaf = Leaf::Other;
            self.push_block(kept.fence, unclosed, false);
        }
        if let Leaf::Fence(fence) = std::mem::replace(&mut self.leaf, Leaf::Other) {
            self.push_block(fence, unclosed, false);
        }
    }

    fn scan_line(&mut self, index: usize, line: &LineSpan, text: &'a str) {
        if self.top_level.opens_file(text) {
            self.make_way_for_top_level_file(index, text);
        }
        if self.closes_kept_fence(index, text) {
            return;
        }
        let mut cursor = LineCursor::new(text);
        let matched = self.match_containers(&mut cursor);
        if !self.continues_fence(index, text, &cursor, matched) {
            self.open_blocks(index, line, text, cursor, matched);
        }
    }

    /// Ends what must not hide the file that the top-level fence `text` on the line `index` opens:
    /// a kept fence, and a bare fence that this one could follow.
    ///
    /// A bare fence is only open here if the two readings pair the fences differently, for
    /// example after `` - ```sh `` closed by an indented `` ``` ``. An unpaired one would
    /// otherwise take every other file up to the end of the reply.
    fn make_way_for_top_level_file(&mut self, index: usize, text: &str) {
        self.end_kept_fence_early();
        if matches!(&self.leaf, Leaf::Fence(fence)
            if fence.opens_top_level && fence.info.is_empty() && fence.matches_fence(text))
        {
            self.end_fence(BlockEnd::before(index));
        }
    }

    /// Reads the line `index` for the kept fence, if there is one. Returns `true` if the line is
    /// its closing fence.
    fn closes_kept_fence(&mut self, index: usize, text: &str) -> bool {
        let Some(kept) = &self.kept else {
            return false;
        };
        let fence = &kept.fence;
        let (column, rest) = LineCursor::new(text).peek();
        if rest.is_empty() {
            if !fence.opens_top_level {
                self.end_kept_fence_early();
            }
            return false;
        }
        // A nested fence is deeper than a top-level one, and so may be its closing fence.
        if column > fence.column.max(MAX_TOP_LEVEL_INDENT) || !fence.matches_fence(rest) {
            return false;
        }
        if !fence.is_closed_by(rest) {
            // This line opens the next file only if it is as long as the kept fence. Then the
            // same bare fence ends it in the reading that ignores lists, so the two readings
            // go on in step and no later file is lost.
            let top_level = fence.opens_top_level;
            let same_length =
                parse_fence_open(rest).is_some_and(|(_, len, _)| len == fence.fence_len);
            if !top_level || same_length {
                self.end_kept_fence_early();
            }
            // A top-level fence of another kind, opened since then, must not hide the file.
            if top_level
                && same_length
                && matches!(&self.leaf, Leaf::Fence(fence) if fence.opens_top_level)
            {
                self.end_fence(BlockEnd::before(index));
            }
            return false;
        }
        if let Some(kept) = self.kept.take() {
            self.blocks.truncate(kept.blocks_before);
            self.containers = kept.containers;
            self.leaf = Leaf::Other;
            self.push_block(kept.fence, BlockEnd::closed_by(index), true);
        }
        true
    }

    /// Reads the line `index` for the open fence, if there is one. `cursor` is behind the
    /// prefixes of the `matched` containers that the line continues. Returns `true` if the line
    /// belongs to the fence, as code or as its closing fence.
    fn continues_fence(
        &mut self,
        index: usize,
        text: &str,
        cursor: &LineCursor<'_>,
        matched: usize,
    ) -> bool {
        let can_keep = self.kept.is_none();
        let left_item = matched < self.containers.len();
        let Leaf::Fence(fence) = &mut self.leaf else {
            return false;
        };

        if left_item && can_keep && fence.opens_top_level && !fence.has_code {
            fence.ignores_items = true;
        }
        if fence.ignores_items {
            if fence.is_closed_by(text) {
                self.end_fence(BlockEnd::closed_by(index));
            }
            return true;
        }

        if left_item {
            let may_go_on = can_keep
                && !fence.in_blockquote
                && (fence.opens_top_level || !self.after_blank_line);
            if !may_go_on {
                self.end_fence(BlockEnd::before(index));
                return false;
            }
            let text_runs_on = fence.has_code && !self.after_blank_line;
            self.keep_fence(BlockEnd::before(index), text_runs_on);
            return self.closes_kept_fence(index, text);
        }

        let (indent, rest) = cursor.peek();
        if indent < CODE_INDENT && fence.matches_fence(rest) {
            let too_deep = fence.opens_top_level && cursor.column + indent > MAX_TOP_LEVEL_INDENT;
            if !fence.is_closed_by(rest) {
                fence.inner_fence_open = too_deep;
            } else if !too_deep || !can_keep {
                self.end_fence(BlockEnd::closed_by(index));
                return true;
            } else if fence.inner_fence_open {
                fence.inner_fence_open = false;
            } else {
                self.keep_fence(BlockEnd::closed_by(index), false);
                return true;
            }
        }
        fence.has_code |= !rest.is_empty();
        true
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
        text: &str,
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

            let fence_start = line.content_end - rest.len();
            let after_marker = !is_blank(self.input.get(line.start..fence_start).unwrap_or(""));
            let innermost = matched
                .checked_sub(1)
                .and_then(|last| self.containers.get(last));
            let on_list_marker_line =
                after_marker && matches!(innermost, Some(Container::ListItem { .. }));
            if let Some((fence_char, fence_len, _)) = parse_fence_open(rest)
                && !(on_list_marker_line && is_fence_mention(rest, fence_len))
            {
                let in_blockquote = self
                    .containers
                    .iter()
                    .take(matched)
                    .any(|container| matches!(container, Container::Blockquote));
                let fence = OpenFence {
                    fence_char,
                    fence_len,
                    in_blockquote,
                    line_index,
                    column: cursor.column + indent,
                    opens_top_level: parse_fence_open(text).is_some(),
                    has_code: false,
                    ignores_items: false,
                    inner_fence_open: false,
                    info: rest.get(fence_len..).unwrap_or("").trim(),
                    // Include plain indentation, but not a list marker on the same line.
                    start: if after_marker {
                        fence_start
                    } else {
                        line.start
                    },
                };
                if self
                    .kept
                    .as_ref()
                    .is_some_and(|kept| !kept.fence.opens_top_level)
                {
                    self.end_kept_fence_early();
                }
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

    /// Ends the open fence at `end`, where no more text can join it.
    fn end_fence(&mut self, end: BlockEnd) {
        if let Leaf::Fence(fence) = std::mem::replace(&mut self.leaf, Leaf::Other) {
            self.push_block(fence, end, true);
        }
    }

    /// Turns the open fence into the kept one. CommonMark ends it at `early_end`.
    fn keep_fence(&mut self, early_end: BlockEnd, text_runs_on: bool) {
        if let Leaf::Fence(fence) = std::mem::replace(&mut self.leaf, Leaf::Other) {
            self.kept = Some(KeptFence {
                fence,
                early_end,
                text_runs_on,
                blocks_before: self.blocks.len(),
                containers: self.containers.clone(),
            });
        }
    }

    /// Ends the kept fence, if there is one, where CommonMark ends it. The blocks and containers
    /// found since then stay.
    fn end_kept_fence_early(&mut self) {
        if let Some(kept) = self.kept.take() {
            let block = self.finish_block(kept.fence, kept.early_end, true);
            self.blocks.insert(kept.blocks_before, block);
        }
    }

    fn push_block(&mut self, fence: OpenFence<'a>, end: BlockEnd, closed: bool) {
        if !fence.in_blockquote {
            let block = self.finish_block(fence, end, closed);
            self.blocks.push(block);
        }
    }

    fn finish_block(&self, fence: OpenFence<'a>, end: BlockEnd, closed: bool) -> FencedCode<'a> {
        let code_lines = self.lines.get(fence.line_index + 1..end.code);
        let mut content = self.dedent_lines(code_lines.unwrap_or(&[]), fence.column);
        if closed {
            trim_line_ending(&mut content);
        }
        let last_line = end
            .block
            .checked_sub(1)
            .and_then(|last| self.lines.get(last));
        FencedCode {
            info: fence.info,
            content,
            closed,
            start: fence.start,
            end: last_line.map_or(self.input.len(), |line| line.end),
        }
    }

    /// Joins `lines` without the indentation that all non-blank ones share, up to `max_columns`.
    fn dedent_lines(&self, lines: &[LineSpan], max_columns: usize) -> String {
        let shared_columns = lines
            .iter()
            .map(|line| LineCursor::new(self.text(line)).peek())
            .filter(|(_, rest)| !rest.is_empty())
            .map(|(indent, _)| indent)
            .fold(max_columns, usize::min);

        let mut code = String::new();
        for line in lines {
            let mut cursor = LineCursor::new(self.text(line));
            cursor.skip_columns(shared_columns);
            cursor.append_remaining_to(&mut code);
            code.push_str(self.input.get(line.content_end..line.end).unwrap_or(""));
        }
        code
    }
}

/// Returns `true` if `text`, the start of a list item's text, only mentions the fence of
/// `fence_len` bytes that it starts with, as in `~~~ is one of them` or `~~~, the tildes`.
///
/// An info string follows its fence directly and starts with a language, a file name or
/// attributes in braces.
fn is_fence_mention(text: &str, fence_len: usize) -> bool {
    let after_fence = text.get(fence_len..).unwrap_or("");
    !is_blank(after_fence)
        && !after_fence.starts_with(|first: char| {
            first.is_alphanumeric() || matches!(first, '{' | '.' | ':' | '_')
        })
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

    /// Appends the unread text. A partly consumed tab is kept as a tab, because spaces in its
    /// place would break a Makefile.
    fn append_remaining_to(&self, out: &mut String) {
        if self.pending_tab_columns > 0 {
            out.push('\t');
        }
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

#[cfg(test)]
mod tests {
    use super::Scanner;

    /// Each line is read once by the scan and twice to remove the indentation of its block. Code
    /// that a kept fence reads in both ways can be part of two blocks.
    const MAX_READS_PER_LINE: usize = 5;

    #[test]
    fn hostile_replies_of_one_megabyte_read_each_line_a_fixed_number_of_times() {
        const SIZE: usize = 1_000_000;
        let fill = |unit: &str, size: usize| unit.repeat(size / unit.len());
        let halves = |first: &str, second: &str| {
            format!(
                "{}\ntext\n\n{}",
                fill(first, SIZE / 2),
                fill(second, SIZE / 2)
            )
        };
        let replies = [
            halves("- ~~~\n", "```\n"),
            halves("- ~~~\n", "~~~z\n"),
            halves("- ~~~a\n  x\n\ny\n", "```\n"),
            halves("- ~~~a\n  x\ny\n", "```\n"),
            halves("1. a\n   ```sh\n   x\ny\n", "~~~\n"),
            halves("1. a\n   ```sh\n   x\n     ```\n", "     ```\n"),
            halves("1. a\n   ~~~sh\n   x\ny\n", "- ```\n  x\n"),
            halves("   ~~~~sh\n", "- ~~~\nx\n"),
            fill("- ```\n  x\n  ```\n```sh\n", SIZE),
            fill("1. ```a\n```\n   ```b\n x\n", SIZE),
        ];
        for reply in &replies {
            for complete in [true, false] {
                let mut scanner = Scanner::new(reply);
                scanner.scan(complete);
                let reads = scanner.line_reads.get();
                let lines = scanner.lines.len();
                assert!(
                    reads <= lines * MAX_READS_PER_LINE,
                    "{reads} reads of {lines} lines that start with {:?}",
                    reply.get(..24)
                );
            }
        }
    }

    #[test]
    fn last_fenced_code_block_handles_multiple_tildes_and_nested_fences() {
        let multi = "Intro\n```rs\nlet a = 1;\n```\nMiddle\n~~~py\nprint(2)\n~~~\n";
        assert_eq!(
            super::last_fenced_code_block(multi, true).as_deref(),
            Some("print(2)")
        );

        let nested = "````md\n```rust\nfn inside() {}\n```\n````";
        assert_eq!(
            super::last_fenced_code_block(nested, true).as_deref(),
            Some("```rust\nfn inside() {}\n```")
        );
    }

    #[test]
    fn last_fenced_code_block_handles_unclosed_kept_and_blockquoted_fences() {
        let unclosed = "Text\n```rust\nfn partial() {";
        assert_eq!(
            super::last_fenced_code_block(unclosed, false).as_deref(),
            Some("fn partial() {")
        );
        assert_eq!(
            super::last_fenced_code_block(unclosed, true).as_deref(),
            Some("fn partial() {")
        );

        // KeptFence inside a list item ends early at a blank line when `complete = true`.
        let list_unclosed = "1. Step\n   ```sh\n   echo one\n\nunindented";
        assert_eq!(
            super::last_fenced_code_block(list_unclosed, false).as_deref(),
            Some("   echo one\n\nunindented")
        );
        assert_eq!(
            super::last_fenced_code_block(list_unclosed, true).as_deref(),
            Some("echo one\n")
        );

        // Fences inside blockquotes are ignored; earlier top-level fence is returned instead.
        let quoted = "```js\nconst ok = 1;\n```\n\n> ```js\n> const ignored = 2;\n> ```";
        assert_eq!(
            super::last_fenced_code_block(quoted, true).as_deref(),
            Some("const ok = 1;")
        );
        assert_eq!(
            super::last_fenced_code_block("> ```js\n> const only_quoted = 1;\n> ```", true),
            None
        );
    }

    #[test]
    fn last_fenced_code_block_skips_empty_and_whitespace_blocks() {
        let trailing_empty = "```rust\nfn real() {}\n```\n\n```rust\n```\n\n```\n   \n```";
        assert_eq!(
            super::last_fenced_code_block(trailing_empty, true).as_deref(),
            Some("fn real() {}")
        );
        assert_eq!(
            super::last_fenced_code_block("```rust\n```\n```\n\t \n```", true),
            None
        );
        assert_eq!(super::last_fenced_code_block("no code here", true), None);
    }
}
