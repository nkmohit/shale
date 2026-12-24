//! Streaming HTML-to-text extraction for untrusted `@url` pages.
//!
//! [`HtmlTextExtractor`] is a small state machine that follows the tokenization rules of the
//! HTML standard where they affect visible text. It exists instead of a full parser because the
//! input is hostile by assumption, and it gives three guarantees:
//!
//! - **Linear time.** Every character is consumed once. The single exception is a tag that is
//!   still open at end of input, which is re-read at most once more by
//!   [`HtmlTextExtractor::finish`].
//! - **Chunk invariance.** Input may be split anywhere, so a page can be converted while it
//!   downloads and the download can stop as soon as the text budget is used up.
//! - **Bounded output.** Only extracted text counts toward the budget. Script, style, SVG,
//!   `noscript` and comment bytes are dropped as they arrive.

use markup5ever::data::{C1_REPLACEMENTS, NAMED_ENTITIES};

/// How much of an unclosed tag is read again before checking whether to stop.
const REREAD_PIECE_BYTES: usize = 64 * 1024;

/// Longest entity name in the HTML standard, without `&` and `;`.
const MAX_ENTITY_NAME_BYTES: usize = 31;

/// Code containing longer runs of both fence characters is emitted without a fence.
const MAX_FENCE_LEN: usize = 32;

/// Converts an HTML document into clean, readable plain text.
///
/// Scripts, styles, comments and markup are removed, paragraph boundaries are kept, `<pre>`
/// blocks become fenced code with their whitespace intact, and table cells are separated
/// by ` | `.
#[must_use]
pub fn strip_html_to_text(html: &str) -> String {
    let mut extractor = HtmlTextExtractor::new(usize::MAX);
    extractor.push(html);
    extractor.finish(false, || false).0
}

/// Where the tokenizer is within an open tag. Needed to tell a `>` or `/` that belongs to an
/// attribute value from one that ends the tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagPart {
    /// Tag name, attribute names, or whitespace between them.
    Names,
    /// Directly after `=`.
    ValueStart,
    Unquoted,
    Quoted(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    /// After `&`; the name so far is in `buf`.
    Entity,
    /// After `<`, `</`, `<!` or `<!-`; the exact characters are in `buf`.
    TagOpen,
    /// Inside a tag; its raw text from `<` onward is in `buf`.
    Tag(TagPart),
    /// Inside a doctype, processing instruction or malformed tag, dropped up to `>`.
    Bogus,
    /// Inside `<!--`, with the number of `-` characters seen immediately before this point.
    Comment {
        dashes: usize,
    },
    /// Inside an element whose content is dropped. `matched` counts how many bytes of
    /// `</name` have just been seen.
    Skip {
        name: &'static str,
        matched: usize,
    },
}

/// Incremental HTML-to-text converter. See the module documentation for its guarantees.
#[derive(Debug)]
pub(crate) struct HtmlTextExtractor {
    state: State,
    buf: String,
    /// Cleared only while re-reading a tag whose quote was never closed.
    honor_quotes: bool,
    sink: TextSink,
}

impl HtmlTextExtractor {
    /// Creates an extractor that keeps at most `max_text_bytes` of extracted text.
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            state: State::Text,
            buf: String::new(),
            honor_quotes: true,
            sink: TextSink::new(max_text_bytes),
        }
    }

    /// `true` once text had to be dropped because the budget is used up. Further input is ignored.
    pub(crate) fn is_full(&self) -> bool {
        self.sink.full
    }

    pub(crate) fn push(&mut self, html: &str) {
        let mut rest = html;
        while !self.sink.full {
            // Jump over dropped content instead of stepping through it.
            let next_relevant = match self.state {
                State::Skip { matched: 0, .. } => Some('<'),
                State::Comment { dashes: 0 } => Some('-'),
                State::Bogus => Some('>'),
                _ => None,
            };
            if let Some(needle) = next_relevant {
                let Some(at) = rest.find(needle) else {
                    return;
                };
                rest = &rest[at..];
            }

            let Some(c) = rest.chars().next() else {
                return;
            };
            rest = &rest[c.len_utf8()..];
            // A character is refused at most once: every refusal switches to `State::Text`,
            // which accepts everything.
            while !self.consume(c) {}
        }
    }

    /// Feeds one character to the current state. Returns `false` if the state ended just before
    /// `c`, so that `c` has to be consumed again as text.
    fn consume(&mut self, c: char) -> bool {
        match self.state {
            State::Text => match c {
                '<' => {
                    self.buf.clear();
                    self.buf.push('<');
                    self.state = State::TagOpen;
                }
                '&' => {
                    self.buf.clear();
                    self.state = State::Entity;
                }
                _ => self.sink.push_char(c),
            },
            State::Entity => {
                if c == ';' {
                    self.end_entity(true);
                } else if self.buf.len() < MAX_ENTITY_NAME_BYTES
                    && (c.is_ascii_alphanumeric() || (c == '#' && self.buf.is_empty()))
                {
                    self.buf.push(c);
                } else {
                    // `?a=1&copy=2` is a query string, not a copyright sign.
                    if c == '=' {
                        self.emit_entity_source(false);
                    } else {
                        self.end_entity(false);
                    }
                    self.state = State::Text;
                    return false;
                }
            }
            State::TagOpen => return self.consume_tag_open(c),
            State::Tag(part) => {
                let quoted = self.honor_quotes && matches!(part, TagPart::Quoted(_));
                if c == '>' && !quoted {
                    let self_closing = part == TagPart::Names && self.buf.ends_with('/');
                    self.end_tag(self_closing);
                    return true;
                }
                self.buf.push(c);
                self.state = State::Tag(match part {
                    TagPart::Names if c == '=' => TagPart::ValueStart,
                    TagPart::ValueStart if c == '"' || c == '\'' => TagPart::Quoted(c),
                    TagPart::ValueStart if !c.is_whitespace() => TagPart::Unquoted,
                    TagPart::Unquoted if c.is_whitespace() => TagPart::Names,
                    TagPart::Quoted(quote) if c == quote => TagPart::Names,
                    unchanged => unchanged,
                });
            }
            State::Bogus => {
                if c == '>' {
                    self.state = State::Text;
                }
            }
            State::Comment { dashes } => {
                self.state = match c {
                    '-' => State::Comment { dashes: dashes + 1 },
                    '>' if dashes >= 2 => State::Text,
                    _ => State::Comment { dashes: 0 },
                };
            }
            State::Skip { name, matched } => self.consume_skipped(c, name, matched),
        }
        true
    }

    fn consume_tag_open(&mut self, c: char) -> bool {
        self.state = match (self.buf.as_str(), c) {
            ("<" | "</", _) if c.is_ascii_alphabetic() => {
                self.buf.push(c);
                State::Tag(TagPart::Names)
            }
            ("<", '/' | '!') | ("<!", '-') => {
                self.buf.push(c);
                State::TagOpen
            }
            // `<!-->` and `<!--->` are complete, empty comments, so the opening dashes count.
            ("<!-", '-') => State::Comment { dashes: 2 },
            ("<", '?') => State::Bogus,
            // A lone `<`, as in `a < b`, is text.
            ("<", _) => {
                self.sink.push_char('<');
                self.state = State::Text;
                return false;
            }
            (_, '>') => State::Text,
            _ => State::Bogus,
        };
        true
    }

    fn consume_skipped(&mut self, c: char, name: &'static str, matched: usize) {
        let expected = b"</"
            .iter()
            .chain(name.as_bytes())
            .nth(matched)
            .map(|&byte| char::from(byte));
        self.state = match expected {
            Some(expected) if c.eq_ignore_ascii_case(&expected) => State::Skip {
                name,
                matched: matched + 1,
            },
            None if c == '>' => State::Text,
            // `</script foo>` also closes the element.
            None if c.is_whitespace() || c == '/' => State::Bogus,
            _ => State::Skip {
                name,
                matched: usize::from(c == '<'),
            },
        };
    }

    fn end_tag(&mut self, self_closing: bool) {
        let inner = self.buf.trim_start_matches('<');
        let is_closing = inner.starts_with('/');
        let name = inner
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();

        let skipped = match name.as_str() {
            "script" => Some("script"),
            "style" => Some("style"),
            "noscript" => Some("noscript"),
            "svg" => Some("svg"),
            _ => None,
        };
        self.state = match skipped {
            Some(name) if !is_closing && !self_closing => State::Skip { name, matched: 0 },
            _ => State::Text,
        };
        self.sink.tag(&name, is_closing);
    }

    fn end_entity(&mut self, has_semicolon: bool) {
        self.state = State::Text;
        if let Some((first, second)) = decode_entity(&self.buf, has_semicolon) {
            self.sink.push_char(first);
            if let Some(second) = second {
                self.sink.push_char(second);
            }
        } else {
            self.emit_entity_source(has_semicolon);
        }
    }

    fn emit_entity_source(&mut self, has_semicolon: bool) {
        self.sink.push_char('&');
        self.sink.push_text(&self.buf);
        if has_semicolon {
            self.sink.push_char(';');
        }
    }

    /// Ends the document and returns the text and whether the budget cut it short.
    ///
    /// `input_truncated` says that the input was cut off rather than complete. A half-received
    /// tag is then dropped. In a complete document a `<` that never finds its `>` is text.
    ///
    /// `is_stopped` is asked between pieces of an unclosed tag, which can be most of the page.
    /// Once it returns `true`, the rest is skipped.
    pub(crate) fn finish(
        mut self,
        input_truncated: bool,
        is_stopped: impl Fn() -> bool,
    ) -> (String, bool) {
        if !input_truncated {
            if let State::Tag(_) = self.state
                && self.buf.contains('>')
            {
                // An unclosed quote swallowed the rest of the page. Read that part once more,
                // this time ending tags at the first `>`. If a tag is still open afterwards it
                // contains no `>` at all, so this cannot repeat.
                let swallowed = std::mem::take(&mut self.buf);
                self.honor_quotes = false;
                self.state = State::Text;
                let mut rest = swallowed.as_str();
                while !rest.is_empty() && !self.sink.full && !is_stopped() {
                    let (piece, after) =
                        rest.split_at(rest.floor_char_boundary(REREAD_PIECE_BYTES));
                    self.push(piece);
                    rest = after;
                }
            }
            match self.state {
                State::Entity => self.end_entity(false),
                State::Tag(_) | State::TagOpen => self.sink.push_text(&self.buf),
                _ => {}
            }
        }
        self.sink.finish()
    }
}

/// Decodes an entity given without `&` and `;`. A few named entities expand to two characters.
fn decode_entity(name: &str, has_semicolon: bool) -> Option<(char, Option<char>)> {
    if let Some(number) = name.strip_prefix('#') {
        return decode_numeric_entity(number).map(|c| (c, None));
    }
    // The table lists `amp;` for every entity, plus `amp` for the legacy ones that browsers
    // accept without a semicolon. It also maps every proper prefix of a name to `(0, 0)`.
    let (first, second) = if has_semicolon {
        *NAMED_ENTITIES.get(format!("{name};").as_str())?
    } else {
        *NAMED_ENTITIES.get(name)?
    };
    if first == 0 {
        return None;
    }
    Some((
        char::from_u32(first)?,
        char::from_u32(second).filter(|&c| c != '\0'),
    ))
}

fn decode_numeric_entity(number: &str) -> Option<char> {
    let (digits, radix) = match number.strip_prefix(['x', 'X']) {
        Some(hex) => (hex, 16),
        None => (number, 10),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    // Per the HTML standard, NUL, surrogates and out-of-range numbers become U+FFFD, and
    // 0x80..=0x9F mean their windows-1252 characters (`&#151;` is an em dash).
    let code = u32::from_str_radix(digits, radix).unwrap_or(u32::MAX);
    let c1_index = code.checked_sub(0x80).and_then(|i| usize::try_from(i).ok());
    if let Some(Some(replacement)) = c1_index.and_then(|i| C1_REPLACEMENTS.get(i)) {
        return Some(*replacement);
    }
    Some(
        char::from_u32(code)
            .filter(|&c| c != '\0')
            .unwrap_or(char::REPLACEMENT_CHARACTER),
    )
}

/// Lays out text characters and tag boundaries as plain text.
///
/// Whitespace and separators are kept pending until the next visible character, so runs
/// collapse and none is left dangling at the end.
#[derive(Debug)]
struct TextSink {
    out: String,
    limit: usize,
    /// Set when text was dropped because it did not fit into `limit`.
    full: bool,
    /// Pending line breaks requested by tags (at most 2, which is one blank line).
    tag_breaks: usize,
    /// Pending line breaks that were present in the source text (at most 2).
    source_breaks: usize,
    space: bool,
    /// Pending ` | ` separators; more than one if cells were empty.
    cell_separators: usize,
    in_row: bool,
    row_has_text: bool,
    /// Between `<td>` and its first text, or after `</td>`. Block tags cause no line break here,
    /// so `<td><p>a</p></td>` stays on its row.
    at_cell_edge: bool,
    /// The last thing written was a code fence, which must stay alone on its line.
    after_fence: bool,
    /// Verbatim content of the open `<pre>`.
    pre: Option<String>,
}

impl TextSink {
    fn new(limit: usize) -> Self {
        Self {
            out: String::new(),
            limit,
            full: false,
            tag_breaks: 0,
            source_breaks: 0,
            space: false,
            cell_separators: 0,
            in_row: false,
            row_has_text: false,
            at_cell_edge: false,
            after_fence: false,
            pre: None,
        }
    }

    fn push_text(&mut self, text: &str) {
        for c in text.chars() {
            if self.full {
                return;
            }
            self.push_char(c);
        }
    }

    fn push_char(&mut self, c: char) {
        if self.full {
            return;
        }
        if self.pre.is_some() {
            self.push_pre_char(c);
        } else if c == '\n' && !self.in_row {
            self.source_breaks = (self.source_breaks + 1).min(2);
        } else if c.is_whitespace() {
            self.space = true;
        } else {
            self.flush_separators();
            self.append(c.encode_utf8(&mut [0; 4]));
            self.row_has_text = true;
            self.at_cell_edge = false;
            self.after_fence = false;
        }
    }

    fn push_pre_char(&mut self, c: char) {
        let Some(pre) = self.pre.as_mut() else {
            return;
        };
        if self.out.len() + pre.len() + c.len_utf8() > self.limit {
            self.full = true;
            return;
        }
        match c {
            '\r' => {}
            // Code samples often use no-break spaces for indentation.
            '\u{a0}' => pre.push(' '),
            _ => pre.push(c),
        }
    }

    fn append(&mut self, text: &str) {
        if self.full || self.out.len() + text.len() > self.limit {
            self.full = true;
        } else {
            self.out.push_str(text);
        }
    }

    fn flush_separators(&mut self) {
        if !self.out.is_empty() {
            match self.tag_breaks.max(self.source_breaks) {
                0 if self.space && self.cell_separators == 0 => self.append(" "),
                0 => {}
                1 => self.append("\n"),
                _ => self.append("\n\n"),
            }
        }
        // `full` ends this loop early, so a page of empty cells cannot exceed the budget.
        while self.cell_separators > 0 && !self.full {
            if !self.out.is_empty() && !self.out.ends_with([' ', '\n']) {
                self.append(" ");
            }
            self.append("| ");
            self.cell_separators -= 1;
        }
        self.clear_separators();
    }

    fn clear_separators(&mut self) {
        self.tag_breaks = 0;
        self.source_breaks = 0;
        self.space = false;
        self.cell_separators = 0;
    }

    fn request_breaks(&mut self, count: usize) {
        if !self.at_cell_edge {
            self.tag_breaks = self.tag_breaks.max(count);
        }
    }

    fn tag(&mut self, name: &str, is_closing: bool) {
        if self.pre.is_some() {
            self.tag_in_pre(name, is_closing);
            return;
        }
        match name {
            "pre" if !is_closing => {
                self.cell_separators = 0;
                self.at_cell_edge = false;
                self.request_breaks(2);
                self.pre = Some(String::new());
            }
            "td" | "th" => self.cell(is_closing),
            "table" | "thead" | "tbody" | "tfoot" | "tr" => {
                self.in_row = false;
                self.at_cell_edge = false;
                self.cell_separators = 0;
                self.request_breaks(if name == "table" { 2 } else { 1 });
            }
            "br" if !self.at_cell_edge => self.tag_breaks = (self.tag_breaks + 1).min(2),
            _ => self.request_breaks(breaks_around(name)),
        }
    }

    fn cell(&mut self, is_closing: bool) {
        if !self.in_row {
            if !is_closing {
                self.request_breaks(1);
                self.in_row = true;
                self.row_has_text = false;
                self.at_cell_edge = true;
            }
            return;
        }
        if !self.after_fence {
            // Breaks requested inside the previous cell must not split the row. Before the
            // row's first text, the pending break is the one that starts the row.
            if self.row_has_text {
                self.tag_breaks = 0;
                self.source_breaks = 0;
            }
            if !is_closing {
                self.cell_separators += 1;
            }
        }
        self.at_cell_edge = true;
    }

    fn tag_in_pre(&mut self, name: &str, is_closing: bool) {
        if name == "pre" {
            if is_closing {
                self.end_pre();
            }
            return;
        }
        let at_line_start = self
            .pre
            .as_ref()
            .is_none_or(|pre| pre.is_empty() || pre.ends_with('\n'));
        // Highlighters wrap each line of code in a `<div>`, `<li>` or `<tr>`.
        if name == "br" || (!at_line_start && (name == "tr" || breaks_around(name) > 0)) {
            self.push_pre_char('\n');
        } else if !at_line_start && !is_closing && matches!(name, "td" | "th") {
            self.push_pre_char(' ');
        }
    }

    /// Writes the collected `<pre>` content as a fenced block, shortened if the budget needs it.
    fn end_pre(&mut self) {
        let Some(pre) = self.pre.take() else {
            return;
        };
        let code = pre.trim_start_matches('\n').trim_end();
        if code.is_empty() {
            return;
        }

        let fence = fence_for(code);
        let breaks = if self.out.is_empty() {
            0
        } else {
            self.tag_breaks.max(self.source_breaks)
        };
        let overhead = breaks + 2 * (fence.len() + 1);
        let available = self.limit.saturating_sub(self.out.len() + overhead);
        let kept = &code[..code.floor_char_boundary(available)];
        self.full |= kept.len() < code.len();
        if kept.is_empty() {
            return;
        }

        self.out.push_str(&"\n\n"[..breaks]);
        if fence.is_empty() {
            self.out.push_str(kept);
        } else {
            self.out.push_str(&fence);
            self.out.push('\n');
            self.out.push_str(kept);
            self.out.push('\n');
            self.out.push_str(&fence);
        }
        self.clear_separators();
        self.tag_breaks = 2;
        self.after_fence = true;
        self.row_has_text = true;
    }

    fn finish(mut self) -> (String, bool) {
        self.end_pre();
        self.out.truncate(self.out.trim_end().len());
        (self.out, self.full)
    }
}

/// Returns a Markdown fence that `code` cannot close early, or an empty string if that would
/// take an absurdly long one.
fn fence_for(code: &str) -> String {
    ['`', '~']
        .into_iter()
        .map(|mark| {
            let longest_run = code
                .split(|c| c != mark)
                .map(str::len)
                .max()
                .unwrap_or_default();
            (mark, (longest_run + 1).max(3))
        })
        .find(|&(_, len)| len <= MAX_FENCE_LEN)
        .map(|(mark, len)| mark.to_string().repeat(len))
        .unwrap_or_default()
}

/// Line breaks that separate an element from its surroundings: 2 for a blank line, 0 for inline.
fn breaks_around(name: &str) -> usize {
    match name {
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre" | "table" | "blockquote" | "ul"
        | "ol" | "dl" | "hr" | "figure" | "title" => 2,
        "div" | "li" | "dt" | "dd" | "section" | "article" | "main" | "header" | "footer"
        | "nav" | "aside" | "address" | "form" | "fieldset" | "legend" | "figcaption"
        | "caption" | "details" | "summary" | "option" | "head" | "body" => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Extracts with `budget`, feeding the input in pieces of `chunk_chars` characters.
    fn extract_chunked(html: &str, budget: usize, chunk_chars: usize) -> (String, bool) {
        let chars: Vec<char> = html.chars().collect();
        let mut extractor = HtmlTextExtractor::new(budget);
        for chunk in chars.chunks(chunk_chars) {
            extractor.push(&chunk.iter().collect::<String>());
        }
        extractor.finish(false, || false)
    }

    #[test]
    fn keeps_code_indentation_separates_cells_and_decodes_entities() {
        let html = "<pre><code>def f(x):\n    if x:\n        return 1\n    return 2</code></pre>\
            <table><tr><th>Name</th><th>Type</th></tr><tr><td>id</td><td>int</td></tr></table>\
            <p>Copyright &copy; 2026 &mdash; it&rsquo;s &ldquo;fine&rdquo;&hellip; &euro;5 &times; 2</p>";
        assert_eq!(
            strip_html_to_text(html),
            "```\ndef f(x):\n    if x:\n        return 1\n    return 2\n```\n\n\
             Name | Type\nid | int\n\n\
             Copyright © 2026 — it’s “fine”… €5 × 2"
        );
    }

    #[test]
    fn table_rows_survive_source_formatting_block_cells_and_empty_cells() {
        let html = "<table>\n <tr>\n  <td>\n   <p>id</p>\n  </td>\n  <td><div>int</div></td>\n </tr>\n\
             <tr><td></td><td><p>text</p></td><td></td><td>x</td></tr>\n</table>after";
        assert_eq!(strip_html_to_text(html), "id | int\n| text | | x\n\nafter");
    }

    #[test]
    fn code_fences_stay_on_their_own_lines_and_outlast_embedded_fences() {
        assert_eq!(
            strip_html_to_text("<tr><td>a</td><td><pre>x\n  y</pre></td><td>b</td></tr>"),
            "a\n\n```\nx\n  y\n```\n\nb"
        );
        assert_eq!(
            strip_html_to_text("<pre>```\ncode\n```</pre>"),
            "````\n```\ncode\n```\n````"
        );
        // One element per line, as emitted by syntax highlighters.
        assert_eq!(
            strip_html_to_text(
                "<pre><div>a:</div><div>&nbsp; b</div><div><br></div><div>c</div></pre>"
            ),
            "```\na:\n  b\n\nc\n```"
        );
    }

    #[test]
    fn entities_follow_the_html_standard() {
        for (html, expected) in [
            ("&amp;lt;", "&lt;"),
            ("&#8212;&#x2014;&#151;", "———"),
            ("&#0;&#xD800;&#99999999999;", "\u{fffd}\u{fffd}\u{fffd}"),
            ("&copy 2026 &amp", "© 2026 &"),
            (
                "/?a=1&copy=2&bogus;&;&#;&#x;",
                "/?a=1&copy=2&bogus;&;&#;&#x;",
            ),
            ("&CounterClockwiseContourIntegral;", "∳"),
            // A proper prefix of an entity name is not an entity.
            ("&CounterClock;", "&CounterClock;"),
        ] {
            assert_eq!(strip_html_to_text(html), expected, "input: {html}");
        }
    }

    #[test]
    fn markup_edge_cases() {
        for (html, expected) in [
            ("a < b and c > d", "a < b and c > d"),
            (r#"<a title="x > y">link</a>"#, "link"),
            ("a<!-->b<!--->c<!-- > - -- x -->d", "abcd"),
            ("a<SCRIPT>if (a</b) '</scripty>'</Script >b", "ab"),
            // The slash belongs to the attribute value, so this element is not self-closing.
            ("a<script src=/x/>hidden</script>b", "ab"),
            ("a<svg />b", "ab"),
            ("a<!-- never closed", "a"),
            ("a<script>never closed", "a"),
            ("a <b", "a <b"),
            ("a <", "a <"),
            // An unclosed quote must not swallow the rest of the page.
            (r#"<p>a</p><a href="x>b</a> c"#, "a\n\nb c"),
        ] {
            assert_eq!(strip_html_to_text(html), expected, "input: {html}");
        }
    }

    #[test]
    fn output_does_not_depend_on_chunk_boundaries() {
        let html = "<!doctype html><title>T &amp; U</title><!-- c --><script>var a = '<p>';</script>\
            <p>Caf&eacute; “x”</p>\r\n<pre>\n a\r\n  b</pre><table><tr><td>1<td>2</table>\
            <a href='un>closed <b>é</b> &lt";
        let whole = strip_html_to_text(html);
        assert!(
            whole.contains("Café “x”\n\n```\n a\n  b\n```\n\n1 | 2"),
            "got: {whole}"
        );
        for chunk_chars in 1..=9 {
            assert_eq!(
                extract_chunked(html, usize::MAX, chunk_chars).0,
                whole,
                "chunks of {chunk_chars}"
            );
        }
    }

    #[test]
    fn budget_is_never_exceeded_and_truncation_is_reported() {
        let html =
            "<p>äöü one</p><pre>  code ``` é\n  more</pre><table><tr><td><td><td>x</table>end";
        let full_len = strip_html_to_text(html).len();
        for budget in 0..=full_len {
            let (text, truncated) = extract_chunked(html, budget, 7);
            assert!(text.len() <= budget, "budget {budget}, got {}", text.len());
            assert_eq!(truncated, budget < full_len, "budget {budget}: {text:?}");
        }
    }

    /// Regression test for #531: these inputs took between 2 and 7 seconds in release builds.
    #[test]
    fn malformed_markup_converts_in_linear_time() {
        // Unoptimized builds are slower, but quadratic behavior would still exceed this by far.
        let limit = if cfg!(debug_assertions) {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(100)
        };
        const SIZE: usize = 512 * 1024;
        for unit in [
            "<",
            "<a ",
            "</",
            "<!",
            "<!-",
            "<!--",
            "<a b='",
            "<a b='>",
            "<script",
            "<script>",
            "<svg></sv",
            "&",
            "&#",
            "&amp",
            "&lt;",
            "<td>",
            "<pre>`",
            "<pre></pre>",
        ] {
            let html = unit.repeat(SIZE / unit.len());
            let started = Instant::now();
            let text = strip_html_to_text(&html);
            let elapsed = started.elapsed();
            assert!(elapsed < limit, "`{unit}` repeated took {elapsed:?}");
            if unit == "<" {
                assert_eq!(text.len(), SIZE);
            }
        }
    }

    /// Stop must not wait until a page that never closes a quote has been read twice.
    #[test]
    fn unclosed_tag_is_not_read_to_the_end_after_stop() {
        let page = format!("<a href=\"{}", "<p>word</p>".repeat(100_000));
        let extract = |pieces_before_stop: usize| {
            let mut extractor = HtmlTextExtractor::new(usize::MAX);
            extractor.push(&page);
            let checks = std::cell::Cell::new(0);
            let (text, _) = extractor.finish(false, || {
                checks.set(checks.get() + 1);
                checks.get() > pieces_before_stop
            });
            text.matches("word").count()
        };
        assert_eq!(extract(usize::MAX), 100_000);
        assert_eq!(extract(0), 0);
        let after_one_piece = extract(1);
        assert!(
            (1..=REREAD_PIECE_BYTES / "<p>word</p>".len() + 1).contains(&after_one_piece),
            "{after_one_piece}"
        );
    }
}
