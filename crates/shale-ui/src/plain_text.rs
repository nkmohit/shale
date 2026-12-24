//! Conversion of Markdown replies to plain text for "Copy plain".
//!
//! The text is parsed once, with the parser that the chat timeline renders with. The walk over
//! the parsed tree only collects *cuts*: exact byte ranges of the source that are Markdown
//! syntax. The result is the source without its cuts, line by line. Text that the parser does
//! not report as syntax is therefore always kept, and nothing can be copied twice.
//!
//! Code and formulas are copied unchanged, except for the indentation that belongs to an
//! enclosing list item or to the fence itself. Links, images, HTML, `*emphasis*`, numbers of
//! ordered lists, task boxes and backslash escapes stay as written.

use std::ops::Range;

use markdown::ParseOptions;
use markdown::mdast::Node;
use shale_core::catch_expected_panic;
use shale_core::math::find_math_spans;

/// Deepest nesting that is examined. Deeper text is kept, with its Markdown syntax.
const MAX_DEPTH: usize = 64;

const BYTE_ORDER_MARK: char = '\u{feff}';

/// Column distance between tab stops, and the indentation that makes a line code.
const TAB_STOP: usize = 4;

/// Strips Markdown formatting into clean plain text. Text that the parser fails on keeps its
/// Markdown syntax.
#[must_use]
pub fn strip_markdown_plain(md: &str) -> String {
    try_strip_markdown_plain(md).unwrap_or_else(|| md.trim().to_owned())
}

/// Strips Markdown formatting like [`strip_markdown_plain`], but returns `None` if the parser
/// fails, for callers that tell the user about it.
#[must_use]
pub fn try_strip_markdown_plain(md: &str) -> Option<String> {
    let root = parse(md)?;
    let mut syntax = Syntax::default();
    syntax.collect(&root, md, 0);
    drop_tree(root);
    Some(PlainText::new(md, syntax).render())
}

/// Parses like the chat timeline. `markdown` 1.0.0 panics on some unusual lists, and then
/// this returns `None`.
fn parse(md: &str) -> Option<Node> {
    catch_expected_panic(|| markdown::to_mdast(md, &ParseOptions::gfm()))?.ok()
}

/// Drops a tree without recursion. Thousands of nested quotes could otherwise overflow the
/// stack of a background thread, which is much smaller than that of the UI thread.
fn drop_tree(root: Node) {
    let mut pending = vec![root];
    while let Some(mut node) = pending.pop() {
        if let Some(children) = node.children_mut() {
            pending.append(children);
        }
    }
}

/// Bytes of the source that are left out, and what takes their place.
#[derive(Clone)]
struct Cut {
    range: Range<usize>,
    replacement: String,
    /// A line that loses its last visible text to this cut is left out as a whole. This is
    /// not so for quote markers: `>` alone stands for a blank line.
    drops_empty_line: bool,
}

impl Cut {
    fn new(range: Range<usize>) -> Self {
        Self {
            range,
            replacement: String::new(),
            drops_empty_line: true,
        }
    }
}

/// Cuts that belong together, such as both markers of bold text: all are made, or none.
type CutGroup = Vec<Cut>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Quote,
    ListItem,
    Footnote,
}

/// A block that puts a marker or indentation in front of the lines inside it.
struct Container {
    kind: ContainerKind,
    range: Range<usize>,
}

/// What the parsed tree says about the source, as byte ranges.
#[derive(Default)]
struct Syntax {
    cuts: Vec<CutGroup>,
    /// Outer containers come before the containers inside them.
    containers: Vec<Container>,
    code_blocks: Vec<Range<usize>>,
    code_spans: Vec<Range<usize>>,
    html_blocks: Vec<Range<usize>>,
    /// Paragraphs, headings and table cells. An inline formula lies within one of them.
    text_blocks: Vec<Range<usize>>,
}

impl Syntax {
    fn collect(&mut self, node: &Node, md: &str, depth: usize) {
        let Some(range) = node_range(node) else {
            return;
        };
        match node {
            Node::Blockquote(_) => self.push_container(ContainerKind::Quote, range),
            Node::ListItem(_) => self.push_container(ContainerKind::ListItem, range),
            Node::FootnoteDefinition(_) => self.push_container(ContainerKind::Footnote, range),
            Node::Code(_) => self.code_blocks.push(range),
            Node::InlineCode(_) => {
                self.cuts.extend(code_span_cuts(md, &range));
                self.code_spans.push(range);
            }
            Node::Html(_) => self.html_blocks.push(range),
            Node::Heading(heading) => {
                // What a heading has around its text is `#` or a line of `=` or `-`.
                let marker_end = range.start + heading_marker_len(md, &range);
                let text_end = heading
                    .children
                    .last()
                    .and_then(node_range)
                    .map_or(marker_end, |last| last.end.max(marker_end));
                self.cuts.push(vec![Cut::new(range.start..marker_end)]);
                self.cuts.push(vec![Cut::new(text_end..range.end)]);
                self.text_blocks.push(range);
            }
            Node::Table(table) => {
                // Between the first and the second row is the `|---|---|` line.
                let mut rows = table.children.iter().filter_map(node_range);
                if let Some(header) = rows.next() {
                    let body = rows.next().map_or(range.end, |row| row.start);
                    self.cuts.push(vec![Cut::new(header.end..body)]);
                }
            }
            Node::TableRow(_) => self.cuts.extend(table_row_cuts(md, &range)),
            Node::Paragraph(_) | Node::TableCell(_) => self.text_blocks.push(range),
            Node::Strong(_) => self.cuts.extend(bold_cuts(md, &range)),
            _ => {}
        }
        if depth == MAX_DEPTH {
            return;
        }
        for child in node.children().into_iter().flatten() {
            // HTML inside a paragraph is ordinary text. Only a block keeps its indentation.
            if matches!(child, Node::Html(_)) && !is_block_parent(node) {
                continue;
            }
            self.collect(child, md, depth + 1);
        }
    }

    fn push_container(&mut self, kind: ContainerKind, range: Range<usize>) {
        self.containers.push(Container { kind, range });
    }
}

fn is_block_parent(node: &Node) -> bool {
    matches!(
        node,
        Node::Root(_) | Node::Blockquote(_) | Node::ListItem(_) | Node::FootnoteDefinition(_)
    )
}

fn node_range(node: &Node) -> Option<Range<usize>> {
    node.position()
        .map(|position| position.start.offset..position.end.offset)
}

/// Length of the `#` marker of a heading with the whitespace around it, or 0 for a heading that
/// is underlined. The first child cannot tell this: if the text starts with an escape such as
/// `\[`, the parser reports a start after the backslash.
fn heading_marker_len(md: &str, range: &Range<usize>) -> usize {
    let raw = md.get(range.clone()).unwrap_or("");
    let is_blank = [' ', '\t'];
    let after_marks = raw.trim_start_matches(is_blank).trim_start_matches('#');
    let text = after_marks.trim_start_matches(is_blank);
    let has_marks = raw.trim_start_matches(is_blank).len() > after_marks.len();
    // `#tag` can be the text of an underlined heading. After a marker comes a space or nothing.
    let ends_marker = after_marks.is_empty() || after_marks.starts_with([' ', '\t', '\n', '\r']);
    if has_marks && ends_marker {
        raw.len() - text.len()
    } else {
        0
    }
}

/// Cuts the backticks of a code span.
fn code_span_cuts(md: &str, range: &Range<usize>) -> Option<CutGroup> {
    let raw = md.get(range.clone())?;
    let mut ticks = raw.bytes().take_while(|&b| b == b'`').count();
    let code = raw.get(ticks..raw.len().checked_sub(ticks)?)?;
    // `` ` `` needs a space on both sides, which is not part of the code.
    if code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty() {
        ticks += 1;
    }
    Some(vec![
        Cut::new(range.start..range.start + ticks),
        Cut::new(range.end - ticks..range.end),
    ])
}

/// Cuts the markers of bold text.
fn bold_cuts(md: &str, range: &Range<usize>) -> Option<CutGroup> {
    let opening = range.start..range.start + 2;
    let closing = range.end.checked_sub(2)?..range.end;
    let is_marker = |at: &Range<usize>| matches!(md.get(at.clone()), Some("**" | "__"));
    if opening.end > closing.start || !is_marker(&opening) || !is_marker(&closing) {
        return None;
    }
    // Markdown also reads `2**10 and 2**20`, `(a+b)**2 = a**2`, `x**n + y**n`, `**/a and b/**/c`
    // or `**/a and b/**` as bold text. A leftover marker does less harm than a changed number or
    // path, so these markers stay.
    let around = |at: &Range<usize>| {
        // The ends of the text count as spaces.
        let before = md.get(..at.start).and_then(|s| s.chars().next_back());
        let after = md.get(at.end..).and_then(|s| s.chars().next());
        (before.unwrap_or(' '), after.unwrap_or(' '))
    };
    let sides = [around(&opening), around(&closing)];
    let in_number_or_path = |(before, after): (char, char)| {
        (before.is_ascii_digit() && after.is_ascii_digit()) || (before, after) == ('/', '/')
    };
    let in_word = |(before, after): (char, char)| {
        before.is_ascii_alphanumeric() && after.is_ascii_alphanumeric()
    };
    let touches_slash = |(before, after): (char, char)| before == '/' || after == '/';
    // The closing marker is not examined for this: `**Total (net)** 2` is bold text.
    let is_power_of_group =
        |(before, after): (char, char)| matches!(before, ')' | ']' | '}') && after.is_ascii_digit();
    if sides.into_iter().any(in_number_or_path)
        || sides.into_iter().all(in_word)
        || sides.into_iter().all(touches_slash)
        || is_power_of_group(around(&opening))
    {
        return None;
    }
    Some(vec![Cut::new(opening), Cut::new(closing)])
}

/// Cuts the outer pipes of a table row and the backslash of `\|`, and turns the other pipes
/// into dashes. The row is read as the parser reads it: a pipe ends a cell also inside code.
fn table_row_cuts(md: &str, range: &Range<usize>) -> Vec<CutGroup> {
    let Some(row) = md.get(range.clone()) else {
        return Vec::new();
    };
    let bytes = row.as_bytes();
    let content_start = row.len() - row.trim_start().len();
    let content_end = row.trim_end().len();
    let mut cuts = Vec::new();
    let mut cut_until = 0usize;
    let mut at = 0usize;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'\\' && matches!(bytes.get(at + 1), Some(b'\\' | b'|')) {
            if bytes.get(at + 1) == Some(&b'|') {
                cuts.push(vec![Cut::new(range.start + at..range.start + at + 1)]);
            }
            at += 2;
            continue;
        }
        if byte == b'|' {
            let before = row.get(..at).map_or(0, |s| s.trim_end().len());
            let after = row
                .get(at + 1..)
                .map_or(row.len(), |s| row.len() - s.trim_start().len());
            let mut cut =
                Cut::new(range.start + before.max(cut_until)..range.start + after.max(at + 1));
            if at != content_start && at + 1 != content_end {
                " — ".clone_into(&mut cut.replacement);
            }
            cut_until = after;
            cuts.push(vec![cut]);
        }
        at += 1;
    }
    cuts
}

/// Where the text of a line starts after the markers and indentation of its containers.
#[derive(Clone, Copy)]
struct LineStart {
    offset: usize,
    /// Column of `offset`.
    column: usize,
    /// Column at which the content of the innermost container starts. A tab can reach past
    /// it, and then this column lies inside the tab.
    content_column: usize,
}

/// How a line is copied.
#[derive(Clone, Copy)]
enum LineKind {
    /// Without the whitespace at both ends.
    Prose,
    /// With its indentation: HTML, and the later lines of a formula.
    Indented,
    /// Unchanged from this offset on.
    Code(usize),
}

struct CodeBlock {
    first_line: usize,
    last_line: usize,
    fence: Option<Fence>,
}

struct Fence {
    start: usize,
    column_in_container: usize,
    closed: bool,
}

struct PlainText<'a> {
    md: &'a str,
    /// Lines without their line endings.
    lines: Vec<Range<usize>>,
    syntax: Syntax,
}

impl<'a> PlainText<'a> {
    fn new(md: &'a str, syntax: Syntax) -> Self {
        let bytes = md.as_bytes();
        let mut lines = Vec::new();
        let mut start = 0usize;
        for (at, &byte) in bytes.iter().enumerate() {
            let crlf = byte == b'\n' && at > 0 && bytes.get(at - 1) == Some(&b'\r');
            if crlf {
                start = at + 1;
            } else if matches!(byte, b'\n' | b'\r') {
                lines.push(start..at);
                start = at + 1;
            }
        }
        if start < md.len() {
            lines.push(start..md.len());
        }
        Self { md, lines, syntax }
    }

    fn render(mut self) -> String {
        // Formulas are found in the text that is neither code nor quote markers.
        let (starts, quote_cuts) = self.line_starts(&[]);
        let formulas = self.formulas(&starts, &quote_cuts);
        // The parser knows no formulas, so what it found inside one is not Markdown.
        let (starts, quote_cuts) = self.line_starts(&formulas);

        let mut cuts: Vec<Cut> = std::mem::take(&mut self.syntax.cuts)
            .into_iter()
            .filter(|group| !group.iter().any(|cut| overlaps(&formulas, &cut.range)))
            .flatten()
            .collect();
        cuts.extend(quote_cuts);

        let mut kinds = vec![LineKind::Prose; self.lines.len()];
        for range in formulas.iter().chain(&self.syntax.html_blocks) {
            let (first, last) = self.line_span(range);
            for line in first..=last {
                // The first line of a formula can begin with prose.
                if self.lines.get(line).is_some_and(|l| l.start >= range.start)
                    && let Some(kind) = kinds.get_mut(line)
                {
                    *kind = LineKind::Indented;
                }
            }
        }
        for range in &self.syntax.code_blocks {
            if !overlaps(&formulas, range) {
                let block = self.code_block(range, &starts);
                self.copy_code(&block, &starts, &mut kinds, &mut cuts);
            }
        }
        self.assemble(&starts, &kinds, merge_cuts(cuts))
    }

    fn assemble(&self, starts: &[LineStart], kinds: &[LineKind], cuts: Vec<Cut>) -> String {
        // `None` is a blank line of prose. Blank lines of code are text.
        let mut out: Vec<Option<String>> = Vec::with_capacity(self.lines.len());
        for ((line, start), kind) in self.lines.iter().zip(starts).zip(kinds) {
            let split = match kind {
                LineKind::Prose => line.end,
                LineKind::Indented => start.offset,
                LineKind::Code(offset) => {
                    let (mut text, _) = self.without_cuts(line.start..start.offset, &cuts);
                    text = text.trim_start().to_owned();
                    text.push_str(self.md.get(*offset..line.end).unwrap_or(""));
                    out.push(Some(text));
                    continue;
                }
            };
            let (before, dropped_before) = self.without_cuts(line.start..split, &cuts);
            let (after, dropped_after) = self.without_cuts(split..line.end, &cuts);
            let text = format!("{}{after}", before.trim_start());
            let text = text.trim_end();
            if !text.is_empty() {
                out.push(Some(text.to_owned()));
            } else if !dropped_before && !dropped_after {
                out.push(None);
            }
        }
        let first = out.iter().position(Option::is_some).unwrap_or(out.len());
        let end = out
            .iter()
            .rposition(Option::is_some)
            .map_or(first, |ix| ix + 1);
        let lines: Vec<&str> = out
            .get(first..end)
            .unwrap_or_default()
            .iter()
            .map(|line| line.as_deref().unwrap_or(""))
            .collect();
        lines.join("\n")
    }

    /// Returns the text of `range` without the cuts, and whether a cut there drops the line if
    /// nothing is left of it. `cuts` are sorted and do not overlap.
    fn without_cuts(&self, range: Range<usize>, cuts: &[Cut]) -> (String, bool) {
        let mut text = String::new();
        let mut drops_line = false;
        let mut at = range.start;
        let first = cuts.partition_point(|cut| cut.range.end <= range.start);
        for cut in cuts.iter().skip(first) {
            if cut.range.start >= range.end {
                break;
            }
            text.push_str(self.md.get(at..cut.range.start).unwrap_or(""));
            if cut.range.start >= range.start {
                text.push_str(&cut.replacement);
            }
            drops_line |= cut.drops_empty_line;
            at = cut.range.end.min(range.end);
        }
        text.push_str(self.md.get(at..range.end).unwrap_or(""));
        (text, drops_line)
    }

    fn line_of(&self, offset: usize) -> usize {
        self.lines
            .partition_point(|line| line.start <= offset)
            .saturating_sub(1)
    }

    /// First and last line of a range.
    fn line_span(&self, range: &Range<usize>) -> (usize, usize) {
        let first = self.line_of(range.start);
        let last = self.line_of(range.end.saturating_sub(1));
        (first, last.max(first))
    }

    /// Moves `start` over whitespace, but not past `column`.
    fn skip_whitespace(
        &self,
        mut start: LineStart,
        line: &Range<usize>,
        column: usize,
    ) -> LineStart {
        for ch in self.md.get(start.offset..line.end).unwrap_or("").chars() {
            let next = match ch {
                ' ' => start.column + 1,
                '\t' => (start.column / TAB_STOP + 1) * TAB_STOP,
                _ => break,
            };
            if next > column {
                start.content_column = column;
                return start;
            }
            start.offset += 1;
            start.column = next;
        }
        start.content_column = start.column;
        start
    }

    /// Finds where the text of every line starts, and the quote markers before it. Containers
    /// that start inside a formula are ignored.
    fn line_starts(&self, formulas: &[Range<usize>]) -> (Vec<LineStart>, Vec<Cut>) {
        let mut starts: Vec<LineStart> = self
            .lines
            .iter()
            .map(|line| {
                // The parser skips a byte order mark at the start of the text.
                let has_mark = line.start == 0 && self.md.starts_with(BYTE_ORDER_MARK);
                LineStart {
                    offset: line.start
                        + if has_mark {
                            BYTE_ORDER_MARK.len_utf8()
                        } else {
                            0
                        },
                    column: 0,
                    content_column: 0,
                }
            })
            .collect();
        let mut cuts = Vec::new();
        for container in &self.syntax.containers {
            let begin = container.range.start;
            if overlaps(formulas, &(begin..begin + 1)) {
                continue;
            }
            let (first, last) = self.line_span(&container.range);
            let mut item_width = TAB_STOP;
            for index in first..=last {
                let (Some(line), Some(start)) = (self.lines.get(index), starts.get_mut(index))
                else {
                    break;
                };
                let text = self.skip_whitespace(*start, line, usize::MAX);
                let rest = self.md.get(text.offset..line.end).unwrap_or("");
                match container.kind {
                    ContainerKind::Quote => {
                        // A line without a marker continues a paragraph of the quote.
                        if !rest.starts_with('>') || text.column >= start.content_column + TAB_STOP
                        {
                            continue;
                        }
                        let has_space = rest.get(1..).is_some_and(|rest| rest.starts_with(' '));
                        let len = 1 + usize::from(has_space);
                        *start = LineStart {
                            offset: text.offset + len,
                            column: text.column + len,
                            content_column: text.column + len,
                        };
                        cuts.push(Cut {
                            drops_empty_line: false,
                            ..Cut::new(text.offset..text.offset + len)
                        });
                    }
                    ContainerKind::ListItem if index == first => {
                        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                        // Without a marker here nothing may be cut, whatever the parser says.
                        if digits == 0 && !rest.starts_with(['-', '*', '+']) {
                            continue;
                        }
                        let marker = LineStart {
                            offset: text.offset + digits + 1,
                            column: text.column + digits + 1,
                            content_column: text.column + digits + 1,
                        };
                        let content = self.skip_whitespace(marker, line, usize::MAX);
                        if digits == 0 {
                            cuts.push(Cut::new(text.offset..content.offset));
                        }
                        // One space belongs to the marker if the item starts with a blank line
                        // or with indented code.
                        let content_column = if content.offset >= line.end
                            || content.column > marker.column + TAB_STOP
                        {
                            marker.column + 1
                        } else {
                            content.column
                        };
                        item_width = content_column.saturating_sub(start.content_column);
                        *start = self.skip_whitespace(marker, line, content_column);
                    }
                    ContainerKind::Footnote if index == first => {
                        // `[^label]:` is kept, but a list, quote or code can follow it on the
                        // same line.
                        let label = text.offset..line.end;
                        if let Some(end) = find_unescaped(self.md, label.clone(), "]:")
                            && let Some(label) = self.md.get(label.start..end)
                        {
                            let column = text.column + label.chars().count();
                            let marker = LineStart {
                                offset: end,
                                column,
                                content_column: column,
                            };
                            *start = self.skip_whitespace(marker, line, usize::MAX);
                        }
                    }
                    ContainerKind::ListItem | ContainerKind::Footnote => {
                        *start =
                            self.skip_whitespace(*start, line, start.content_column + item_width);
                    }
                }
            }
        }
        (starts, cuts)
    }

    /// Returns the ranges of all formulas in order, with their delimiters.
    fn formulas(&self, starts: &[LineStart], quote_cuts: &[Cut]) -> Vec<Range<usize>> {
        // Delimiters in code are not delimiters. Offsets stay the same.
        let mut masked = self.md.as_bytes().to_vec();
        let mut mask = |range: &Range<usize>, with: u8| {
            for byte in masked.get_mut(range.clone()).unwrap_or_default() {
                if !matches!(byte, b'\n' | b'\r') {
                    *byte = with;
                }
            }
        };
        for code in self
            .syntax
            .code_blocks
            .iter()
            .chain(&self.syntax.code_spans)
        {
            mask(code, b'x');
        }
        for cut in quote_cuts.iter().filter(|cut| !cut.drops_empty_line) {
            mask(&cut.range, b' ');
        }
        let Ok(text) = String::from_utf8(masked) else {
            return Vec::new();
        };

        let blocks = self.display_formulas(&text, starts);
        let mut formulas = blocks.clone();
        for range in &self.syntax.text_blocks {
            let mut at = range.start;
            let first = blocks.partition_point(|block| block.end <= range.start);
            let inside = blocks
                .iter()
                .skip(first)
                .take_while(|b| b.start < range.end);
            for (from, to) in inside
                .map(|block| (block.start, block.end))
                .chain([(range.end, range.end)])
            {
                if let Some(prose) = text.get(at..from) {
                    formulas.extend(
                        find_math_spans(prose)
                            .iter()
                            .map(|span| at + span.start..at + span.end),
                    );
                }
                at = at.max(to);
            }
        }
        formulas.sort_unstable_by_key(|formula| formula.start);
        formulas
    }

    /// Finds `$$ … $$` and `\[ … \]` that begin a line. They can contain blank lines, but no
    /// fenced code.
    fn display_formulas(&self, text: &str, starts: &[LineStart]) -> Vec<Range<usize>> {
        let mut fenced: Vec<(usize, usize)> = self
            .syntax
            .code_blocks
            .iter()
            .map(|range| self.code_block(range, starts))
            .filter(|block| block.fence.is_some())
            .map(|block| (block.first_line, block.last_line))
            .collect();
        fenced.push((self.lines.len(), self.lines.len()));

        let mut formulas = Vec::new();
        let mut index = 0usize;
        for (fence_first, fence_last) in fenced {
            let section_end = self.lines.get(fence_first).map_or(text.len(), |l| l.start);
            // Without this, many openings without an end would each be searched to the end.
            let mut unclosed = [false; 2];
            while index < fence_first {
                let start = starts.get(index).map_or(text.len(), |start| start.offset);
                index += 1;
                let line = text.get(start..section_end).unwrap_or("");
                let opening = start + line.len() - line.trim_start_matches([' ', '\t']).len();
                let body = text.get(opening..section_end).unwrap_or("");
                let (which, closing) = if body.starts_with("$$") {
                    (0, "$$")
                } else if body.starts_with("\\[") {
                    (1, "\\]")
                } else {
                    continue;
                };
                if unclosed.get(which).copied().unwrap_or(true) {
                    continue;
                }
                if let Some(end) = find_unescaped(text, opening + 2..section_end, closing) {
                    formulas.push(opening..end);
                    index = self.line_of(end - 1) + 1;
                } else if let Some(unclosed) = unclosed.get_mut(which) {
                    *unclosed = true;
                }
            }
            index = index.max(fence_last + 1);
        }
        formulas
    }

    fn code_block(&self, range: &Range<usize>, starts: &[LineStart]) -> CodeBlock {
        let (first_line, last_line) = self.line_span(range);
        let fence_on = |index: usize| {
            let line = self.lines.get(index)?;
            let start = starts.get(index)?;
            let text = self.skip_whitespace(*start, line, usize::MAX);
            let column_in_container = text.column.saturating_sub(start.content_column);
            let rest = self.md.get(text.offset..line.end)?.trim_end();
            let marker = rest.bytes().next().filter(|b| matches!(b, b'`' | b'~'))?;
            let len = rest.bytes().take_while(|&b| b == marker).count();
            (len >= 3 && column_in_container < TAB_STOP).then_some((
                text.offset,
                column_in_container,
                marker,
                len,
                len == rest.len(),
            ))
        };
        let fence =
            fence_on(first_line).map(|(start, column_in_container, marker, len, _)| Fence {
                start,
                column_in_container,
                closed: last_line > first_line
                    && fence_on(last_line).is_some_and(|(_, _, other, other_len, bare)| {
                        bare && other == marker && other_len >= len
                    }),
            });
        CodeBlock {
            first_line,
            last_line,
            fence,
        }
    }

    /// Marks the lines of a code block, and cuts its fences.
    fn copy_code(
        &self,
        block: &CodeBlock,
        starts: &[LineStart],
        kinds: &mut [LineKind],
        cuts: &mut Vec<Cut>,
    ) {
        let (body, max_indent) = if let Some(fence) = &block.fence {
            if let Some(line) = self.lines.get(block.first_line) {
                cuts.push(Cut::new(fence.start..line.end));
            }
            if fence.closed
                && let (Some(line), Some(start)) =
                    (self.lines.get(block.last_line), starts.get(block.last_line))
            {
                cuts.push(Cut::new(start.offset..line.end));
            }
            let end = block.last_line + usize::from(!fence.closed);
            (block.first_line + 1..end, fence.column_in_container)
        } else {
            (block.first_line..block.last_line + 1, TAB_STOP)
        };
        // Only indentation that all lines share is removed, so that lines keep their alignment.
        let indent = body
            .clone()
            .filter_map(|index| {
                let start = starts.get(index)?;
                let line = self.lines.get(index)?;
                let text = self.skip_whitespace(*start, line, usize::MAX);
                (text.offset < line.end).then(|| text.column.saturating_sub(start.content_column))
            })
            .min()
            .unwrap_or(0)
            .min(max_indent);
        for index in body {
            if let (Some(start), Some(line), Some(kind)) = (
                starts.get(index),
                self.lines.get(index),
                kinds.get_mut(index),
            ) {
                let code = self.skip_whitespace(*start, line, start.content_column + indent);
                *kind = LineKind::Code(code.offset);
            }
        }
    }
}

/// Finds `needle` where no odd number of backslashes comes before it. Returns its end.
fn find_unescaped(text: &str, range: Range<usize>, needle: &str) -> Option<usize> {
    let haystack = text.get(range.clone())?;
    haystack.match_indices(needle).find_map(|(at, _)| {
        let before = haystack.as_bytes().get(..at)?;
        let backslashes = before.iter().rev().take_while(|&&b| b == b'\\').count();
        (backslashes % 2 == 0).then_some(range.start + at + needle.len())
    })
}

/// Tells whether `range` overlaps one of `sorted`, which do not overlap each other.
fn overlaps(sorted: &[Range<usize>], range: &Range<usize>) -> bool {
    sorted
        .get(sorted.partition_point(|other| other.end <= range.start))
        .is_some_and(|other| other.start < range.end)
}

/// Sorts cuts and joins those that overlap.
fn merge_cuts(mut cuts: Vec<Cut>) -> Vec<Cut> {
    cuts.retain(|cut| !cut.range.is_empty());
    cuts.sort_by_key(|cut| cut.range.start);
    let mut merged: Vec<Cut> = Vec::with_capacity(cuts.len());
    for cut in cuts {
        match merged.last_mut() {
            Some(last) if cut.range.start < last.range.end => {
                last.range.end = last.range.end.max(cut.range.end);
                last.replacement.push_str(&cut.replacement);
                last.drops_empty_line |= cut.drops_empty_line;
            }
            _ => merged.push(cut),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use markdown::mdast::Node;

    use super::{node_range, parse, strip_markdown_plain, try_strip_markdown_plain};

    const PYTHON: &str = "#!/usr/bin/env python\n# comment\nclass A:\n    def __init__(self, **kwargs):\n        if 2**10 > 1:\n            print(`x`)\n\n- not a list\n> not a quote\n| a | b |\n** **";

    #[test]
    fn fenced_code_is_copied_byte_for_byte() {
        for fence in ["```", "~~~", "````"] {
            let md = format!("## **Title**\n\n{fence}python\n{PYTHON}\n{fence}\n\nDone `now`.");
            assert_eq!(
                strip_markdown_plain(&md),
                format!("Title\n\n{PYTHON}\n\nDone now.")
            );
            let crlf = strip_markdown_plain(&md.replace('\n', "\r\n"));
            assert_eq!(
                crlf.replace("\r\n", "\n"),
                format!("Title\n\n{PYTHON}\n\nDone now.")
            );
        }
    }

    #[test]
    fn code_at_the_ends_keeps_its_indentation_and_unclosed_code_is_kept() {
        assert_eq!(
            strip_markdown_plain("\n```\n    indented  \n```\n\n"),
            "    indented  "
        );
        assert_eq!(
            strip_markdown_plain("Text\n```py\n  # a\n  **b"),
            "Text\n  # a\n  **b"
        );
        assert_eq!(strip_markdown_plain("```\n```"), "");
        assert_eq!(
            strip_markdown_plain("```mermaid\ngraph TD\n  A-->B\n```"),
            "graph TD\n  A-->B"
        );
    }

    #[test]
    fn fences_in_list_items_and_quotes_are_copied_without_container_indentation() {
        let code = "# note\n\nif a:\n    b(**c)";
        for (lead, indent) in [
            ("1. **Step**\n", "    "),
            ("- **Step**\n\n", "  "),
            ("- a\n  - **Step**\n\n", "      "),
            ("- **Step**\n", "\t"),
            ("> **Step**\n", "> "),
        ] {
            let fenced: String = format!("```py\n{code}\n```\n")
                .lines()
                .map(|line| format!("{indent}{line}\n"))
                .collect();
            let plain = strip_markdown_plain(&format!("{lead}{fenced}\n**After**"));
            assert!(
                plain.contains(&format!("Step\n{code}\n"))
                    || plain.contains(&format!("Step\n\n{code}\n")),
                "{plain:?}"
            );
            assert!(plain.ends_with("\n\nAfter"), "{plain:?}");
        }
        assert_eq!(
            strip_markdown_plain("- ```sh\n  # x\n  ls **/*.rs\n  ```\n- **b**"),
            "# x\nls **/*.rs\nb"
        );
    }

    #[test]
    fn a_shallower_closing_fence_does_not_swallow_the_text_after_it() {
        assert_eq!(
            strip_markdown_plain("1. a\n     ```py\n     # x\n   ```\n**bold**\n\n```\n**c**\n```"),
            "1. a\n# x\nbold\n\n**c**"
        );
    }

    #[test]
    fn prose_loses_its_syntax_and_nothing_else() {
        assert_eq!(
            strip_markdown_plain("### Heading\n> **Bold** `code` text"),
            "Heading\nBold code text"
        );
        assert_eq!(
            strip_markdown_plain("| A | B |\n|---|:-:|\n| `x \\| y` | **2** |"),
            "A — B\nx | y — 2"
        );
        assert_eq!(
            strip_markdown_plain("- one\n* two\n1. three\n\n**over\ntwo lines**"),
            "one\ntwo\n1. three\n\nover\ntwo lines"
        );
        assert_eq!(
            strip_markdown_plain("#702 and `def f(**kwargs)`, `__init__`, 2**10, a__b"),
            "#702 and def f(**kwargs), __init__, 2**10, a__b"
        );
        assert_eq!(strip_markdown_plain("a `` ` `` b ` c"), "a ` b ` c");
        assert_eq!(strip_markdown_plain("> > - **a**"), "a");
        assert_eq!(strip_markdown_plain(" \n\t\n"), "");
    }

    #[test]
    fn hostile_input_neither_panics_nor_loses_text() {
        for unit in [
            "> ", "- ", "`", "**", "__", "~~~\n", "- ```\n", "\\", "é**", "|",
        ] {
            let _ = strip_markdown_plain(&unit.repeat(3_000));
        }
        let varied: String = (1..300).map(|n| format!("{} ", "`".repeat(n))).collect();
        assert_eq!(strip_markdown_plain(&varied), varied.trim());
    }

    /// Splits a marked source. `⟦x⟧` is syntax that must go, and `⟦x→y⟧` becomes `y`. Returns
    /// the source and the expected copy.
    fn unmark(marked: &str) -> (String, String) {
        let (mut source, mut expected) = (String::new(), String::new());
        for part in marked.split('⟦') {
            let (syntax, text) = part.split_once('⟧').unwrap_or(("", part));
            let (from, to) = syntax.split_once('→').unwrap_or((syntax, ""));
            source.push_str(from);
            source.push_str(text);
            expected.push_str(to);
            expected.push_str(text);
        }
        (source, expected)
    }

    fn visible(text: &str) -> String {
        text.chars().filter(|ch| !ch.is_whitespace()).collect()
    }

    /// Every visible character of the source is either marked as syntax here or copied once.
    #[test]
    fn odd_inputs_lose_only_their_syntax() {
        let table = [
            // `$$` and `\[` at the start of a line of nested code.
            "1. ⟦```sql⟧\n   CREATE FUNCTION f() RETURNS int AS $$\n   BEGIN\n     RETURN 1;\n   END;\n   $$ LANGUAGE plpgsql;\n   ⟦```⟧\n2. ⟦**⟧Call it⟦**⟧ with ⟦`⟧SELECT f();⟦`⟧\n",
            "⟦- ⟧⟦```tex⟧\n  \\[ a**b**c\n  ⟦```⟧\n⟦- ⟧⟦**⟧b⟦**⟧ \\] c",
            "⟦- ⟧⟦```⟧\n  $$\n  ⟦```⟧\n\n$$\na**b** - c\n- d\n$$\n\n⟦**⟧e⟦**⟧",
            "⟦> ⟧⟦- ⟧⟦~~~⟧\n⟦> ⟧  > $$\n⟦> ⟧  # `x` **y**\n⟦> ⟧  ⟦~~~⟧\n⟦> ⟧⟦**⟧z⟦**⟧",
            // Powers and other operators.
            "⟦- ⟧2**10 = 1024\n⟦- ⟧2**20 = 1048576",
            "⟦| ⟧2**10⟦ | → — ⟧1024⟦ |⟧\n⟦|---|---|⟧\n⟦| ⟧3**3⟦ | → — ⟧27⟦ |⟧",
            "2**10 and 2**20, x**2 + y**2, ⟦**⟧bold⟦**⟧",
            "a ** b ** c, **open, a__b__c\n\n⟦**⟧重点⟦**⟧内容, 这是⟦**⟧重点⟦**⟧内容",
            "**/*.rs and src/**/*.rs",
            "(a+b)**2 = a**2 + 2ab + b**2, x[1]**2 + y**2",
            "**/*.rs and src/**",
            "Use **/*.rs and src/** here, a/__init__/b",
            "⟦**⟧Total (net)⟦**⟧ 2, (⟦**⟧a⟦**⟧) and ⟦**⟧src/a⟦**⟧ or ⟦**⟧/etc⟦**⟧",
            "*⟦**⟧both⟦**⟧* and ⟦**⟧a *b* c⟦**⟧ and ~~d~~",
            // Formulas.
            "$a**b**c$ ⟦**⟧d⟦**⟧ $5 and $6 ⟦**⟧e⟦**⟧",
            "$$\nx\n===\n> y\n- `z`\n# w\n$$\n⟦# ⟧T",
            "⟦> ⟧\\[\n⟦> ⟧a **b** \\\\\\]\n⟦> ⟧\\]\n⟦> ⟧⟦**⟧c⟦**⟧",
            "$$ never closed\n\n⟦**⟧a⟦**⟧\n\n⟦```⟧\n$$\n⟦```⟧\n⟦**⟧b⟦**⟧",
            "⟦`⟧$⟦`⟧ is ⟦**⟧one⟦**⟧ ⟦`⟧$⟦`⟧",
            // Code spans.
            "⟦`⟧__init__⟦`⟧ ⟦`` ⟧`**`⟦ ``⟧ ⟦`⟧a⟦`⟧ ` **",
            "⟦**⟧a ⟦`⟧**⟦`⟧ b⟦**⟧",
            "⟦> ⟧⟦`⟧a\n⟦> ⟧b⟦`⟧\n\n⟦> ⟧`a\n⟦> ⟧⟦> ⟧b`",
            // Headings, quotes and lists.
            "⟦## ⟧C#⟦ ##⟧\n\n⟦# ⟧a \\#\n\n#tag\n\nTitle\n⟦=====⟧\n\n####### seven",
            "⟦# ⟧\\[ a\n\n⟦## ⟧\\# b⟦ ##⟧\n\n\\*c\n⟦---⟧\n\n#tag\n⟦---⟧\n\n⟦#⟧\n\n⟦> ⟧⟦# ⟧\\_d",
            "⟦> ⟧a\nlazy > b\n    > c\n⟦>⟧\n⟦> ⟧⟦> ⟧d",
            "⟦- ⟧[ ] a\n⟦* ⟧[x] b\n⟦+ ⟧c\n   1) d\n\n- - -\n\n-5 degrees",
            "1.  ⟦```⟧\n    # a\n    ⟦```⟧\n\n        indented **code**\n",
            "text\n\n    # indented\n    - **code**\n\n⟦**⟧a⟦**⟧",
            "⟦```a⟧\n~~~\n``\n    ```\n``` x\n⟦````⟧\n⟦**⟧a⟦**⟧",
            // Tables.
            "⟦| ⟧a ⟦\\⟧| b⟦ | → — ⟧⟦`⟧c ⟦\\⟧| d⟦`⟧⟦ |⟧\n⟦|:-:|--|⟧\n⟦| | → — ⟧e⟦ |⟧",
            "a⟦ | → — ⟧b\n⟦--|--⟧\nc⟦ | → — ⟧⟦**⟧d⟦**⟧\n⟦| ⟧$c$⟦ | → — ⟧⟦**⟧d⟦**⟧\n\n| no | table |",
            // Left as written.
            "[⟦**⟧a⟦**⟧](http://x/**y**) ![**b**](c) <b>⟦**⟧d⟦**⟧</b> &amp; \\*e\\*",
            "<div>\n  **a**\n</div>\n\n[^1]: note ⟦**⟧b⟦**⟧\n\n[c]: http://d/__e__",
            "\u{feff}⟦# ⟧a é⟦**⟧ü⟦**⟧ 👩‍👩‍👧 ⟦**⟧👍⟦**⟧",
            "\u{feff}⟦- ⟧a\n⟦- ⟧b",
            // Blocks on the first line of a footnote.
            "[^1]: 1. Auflage, Berlin 1999.",
            "[^1]: 2023. Annual report, p. 4.",
            "[^1]: ⟦- ⟧Smith",
            "[^1]: ⟦> ⟧⟦- ⟧Smith",
            "[^1]: ⟦- ⟧⟦- ⟧a\n\n[^é\\]:]:   ⟦* ⟧b\n      ⟦+ ⟧c",
            "⟦> ⟧[^1]: ⟦- ⟧a\n\n⟦- ⟧[^2]: ⟦- ⟧b",
            "[^1]: ⟦```sh⟧\n    # x\n    ⟦```⟧\n\nText[^1]",
        ];
        let mut failures = Vec::new();
        for marked in table {
            let (source, expected) = unmark(marked);
            for source in [source.clone(), source.replace('\n', "\r\n")] {
                let plain = strip_markdown_plain(&source);
                if visible(&plain) != visible(&expected) {
                    failures.push(format!("{source:?}\n became {plain:?}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn code_in_a_list_that_looks_like_a_formula_is_copied_once() {
        assert_eq!(
            strip_markdown_plain(
                "1. Run\n   ```sql\n   AS $$\n     RETURN 1;\n   $$ LANGUAGE plpgsql;\n   ```\n2. **Call it** with `SELECT f();`"
            ),
            "1. Run\nAS $$\n  RETURN 1;\n$$ LANGUAGE plpgsql;\n2. Call it with SELECT f();"
        );
    }

    /// Marks the bytes of the source that belong to a syntax node and may be missing in the copy.
    /// This reads the parsed tree in its own way, so that it can disagree with the tested code.
    fn mark_syntax(node: &Node, md: &str, may_go: &mut [bool]) {
        let range = node_range(node).expect("parsed nodes have a position");
        let source = &md[range.clone()];
        let mut mark = |from: usize, to: usize, chars: &str| {
            for (at, ch) in md[from..to].char_indices() {
                if chars.contains(ch) {
                    may_go[from + at] = true;
                }
            }
        };
        let children: Vec<_> = node
            .children()
            .into_iter()
            .flatten()
            .filter_map(node_range)
            .collect();
        match node {
            // `>` is a marker only before the text of a line. All text here has a `w`.
            Node::Blockquote(_) => {
                for (at, _) in source.match_indices('>') {
                    let at = range.start + at;
                    let line_start = md[..at].rfind('\n').map_or(0, |end| end + 1);
                    if !md[line_start..at].contains('w') {
                        mark(at, at + 1, ">");
                    }
                }
            }
            Node::ListItem(_) => {
                let at = range.end - source.trim_start().len();
                mark(at, at + 1, "-*+");
            }
            Node::Code(_) => {
                let first_line = source.lines().next().unwrap_or("");
                let last_line = source.rfind('\n').unwrap_or(0);
                mark(range.start, range.start + first_line.len(), "`~");
                mark(range.start + last_line, range.end, "`~");
            }
            Node::InlineCode(_) => {
                let ticks = source.len() - source.trim_start_matches('`').len();
                mark(range.start, range.start + ticks, "`");
                mark(range.end - ticks, range.end, "`");
            }
            Node::Strong(_) => {
                mark(range.start, range.start + 2, "*_");
                mark(range.end - 2, range.end, "*_");
            }
            Node::Heading(_) => {
                let text_start = children.first().map_or(range.end, |child| child.start);
                let text_end = children.last().map_or(range.end, |child| child.end);
                mark(range.start, text_start, "#");
                mark(text_end, range.end, "#=-");
            }
            Node::Table(_) => {
                let body = children.get(1).map_or(range.end, |row| row.start);
                mark(children[0].end, body, "|-:");
            }
            Node::TableRow(_) => {
                mark(range.start, range.end, "|");
                for (at, _) in source.match_indices("\\|") {
                    mark(range.start + at, range.start + at + 1, "\\");
                }
            }
            _ => {}
        }
        for child in node.children().into_iter().flatten() {
            mark_syntax(child, md, may_go);
        }
    }

    /// Tells whether `plain` is `md` without some of the bytes that may go. Whitespace does not
    /// count, and neither does the dash that stands for the pipe of a table.
    fn loses_only(md: &str, plain: &str, may_go: &[bool]) -> bool {
        let plain: Vec<char> = plain
            .chars()
            .filter(|ch| !ch.is_whitespace() && *ch != '—')
            .collect();
        // Which of several equal characters is missing cannot be seen, so this follows every
        // possible length of the copy so far.
        let mut copied = vec![0usize];
        for (at, ch) in md.char_indices().filter(|(_, ch)| !ch.is_whitespace()) {
            let mut next = Vec::new();
            for &len in &copied {
                if may_go[at] {
                    next.push(len);
                }
                if plain.get(len) == Some(&ch) {
                    next.push(len + 1);
                }
            }
            next.sort_unstable();
            next.dedup();
            copied = next;
        }
        copied.contains(&plain.len())
    }

    #[test]
    fn the_random_test_sees_a_lost_character() {
        let md = "[^1]: - w1 **w2**";
        let mut may_go = vec![false; md.len()];
        let root = parse(md).expect("parse");
        mark_syntax(&root, md, &mut may_go);
        assert!(loses_only(md, "[^1]: w1 w2", &may_go));
        assert!(loses_only(md, md, &may_go));
        for wrong in [
            "^1]: - w1 w2",
            "[^1]: w1 2",
            "[^1]: w1 w2 w2",
            "[^1]: w2 w1",
        ] {
            assert!(!loses_only(md, wrong, &may_go), "{wrong}");
        }
    }

    /// Joins random pieces of Markdown. Words are numbered, so a lost, doubled or moved word is
    /// seen. Every other visible character that is not part of a syntax node must be in the copy
    /// too, once and in its order.
    #[test]
    fn random_input_neither_loses_nor_doubles_text() {
        const STARTS: [&str; 18] = [
            "", "", "", "- ", "1. ", "> ", "  ", "   ", "    ", "\t", "# ", "$$ ", "\\[ ", "| ",
            "- > ", "> - ", "[^1]: ", "[^1]: - ",
        ];
        const JOINTS: [&str; 16] = [
            " ", " ", "**", "**", "__", "`", "``", "$", "$$", "\\]", " | ", "*", "\\", "é", "~~",
            "<",
        ];
        const ENDS: [&str; 10] = [
            "",
            "",
            "",
            "**",
            "`",
            "$$",
            " |",
            "\n",
            "\n---",
            "\n|--|--|",
        ];
        const FENCES: [&str; 6] = ["```", "~~~", "  ```", "   ```", "> ```", "- ```"];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut pick = move |count: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % count as u64).unwrap_or(0)
        };
        // Words can touch once the marker between them is gone, as in `w1**w2**`.
        let words =
            |text: &str| -> String { text.chars().filter(char::is_ascii_alphanumeric).collect() };
        let mut failures = Vec::new();
        for _ in 0..4_000 {
            let mut md = String::new();
            let mut word = 0usize;
            for _ in 0..=pick(9) {
                if pick(4) == 0 {
                    md.push_str(FENCES[pick(FENCES.len())]);
                } else {
                    md.push_str(STARTS[pick(STARTS.len())]);
                    md.push_str(STARTS[pick(STARTS.len())]);
                    for _ in 0..=pick(4) {
                        word += 1;
                        md.push_str(&format!("w{word}"));
                        md.push_str(JOINTS[pick(JOINTS.len())]);
                    }
                    md.push_str(ENDS[pick(ENDS.len())]);
                }
                md.push('\n');
            }
            let plain = strip_markdown_plain(&md);
            let mut may_go = vec![false; md.len()];
            // Without a tree nothing counts as syntax, so all of the text must be copied.
            let parsed = parse(&md);
            if let Some(root) = &parsed {
                mark_syntax(root, &md, &mut may_go);
            }
            assert_eq!(try_strip_markdown_plain(&md).is_some(), parsed.is_some());
            if !loses_only(&md, &plain, &may_go) || words(&plain) != words(&md) {
                failures.push(format!("{md:?}\n became {plain:?}"));
            }
        }
        // The shortest failures are the easiest to understand.
        failures.sort_by_key(String::len);
        failures.truncate(8);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
