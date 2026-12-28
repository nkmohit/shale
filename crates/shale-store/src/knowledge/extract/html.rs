//! Linear-time HTML/XHTML markup stripper with spec-compliant entity decoding.
//!
//! Designed for untrusted local `.html`/`.htm` files and `.epub` XHTML chapters:
//! - Strips all HTML tags, `<script>`, `<style>`, `<noscript>`, `<template>` (nested),
//!   `<svg>` (nested), HTML comments (`<!-- ... -->`), `<!DOCTYPE ...>`, and processing
//!   instructions (`<?...?>`).
//! - Preserves `<![CDATA[...]]>` literal text (for XHTML chapters in EPUBs) without
//!   parsing tags or entities inside CDATA.
//! - Decodes HTML5 named entities and numeric/hex character references (including C1
//!   Windows-1252 replacements) via `markup5ever`.
//! - Preserves block boundaries (paragraphs, headings, list items, table rows/cells,
//!   `<pre>` indentation) without mashing adjacent block words together or splitting
//!   inline-formatted words.
//! - Strictly linear time (`O(N)`) and bounded output (`max_text_bytes`).

use markup5ever::data::{C1_REPLACEMENTS, NAMED_ENTITIES};

use super::MAX_EXTRACTED_TEXT_BYTES;

/// Longest named HTML entity without `&` and `;`.
const MAX_ENTITY_NAME_BYTES: usize = 31;

/// Maximum tag name length we inspect when classifying HTML elements.
const MAX_TAG_NAME_BYTES: usize = 32;

/// Strips HTML markup and decodes entities using the default [`MAX_EXTRACTED_TEXT_BYTES`] cap.
#[must_use]
pub fn strip_html_to_text(html: &str) -> String {
    strip_html_to_text_bounded(html, MAX_EXTRACTED_TEXT_BYTES).0
}

/// Strips HTML5 markup and decodes entities, keeping at most `max_text_bytes` of UTF-8 output.
///
/// Returns `(plain_text, was_truncated)`.
#[must_use]
pub fn strip_html_to_text_bounded(html: &str, max_text_bytes: usize) -> (String, bool) {
    strip_markup_to_text_bounded(html, max_text_bytes, MarkupMode::Html)
}

/// Strips XHTML/XML-mode markup and decodes entities, keeping at most `max_text_bytes` of
/// UTF-8 output. Unlike HTML5 mode, honors XML self-closing syntax on `<script/>`, `<style/>`,
/// `<noscript/>`, and `<template/>` (needed for EPUB XHTML chapters).
#[must_use]
pub(super) fn strip_xhtml_to_text_bounded(xhtml: &str, max_text_bytes: usize) -> (String, bool) {
    strip_markup_to_text_bounded(xhtml, max_text_bytes, MarkupMode::Xhtml)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkupMode {
    Html,
    Xhtml,
}

fn strip_markup_to_text_bounded(
    html: &str,
    max_text_bytes: usize,
    mode: MarkupMode,
) -> (String, bool) {
    let mut state = State::Text;
    let mut entity_buf = String::new();
    let mut honor_quotes = true;
    let mut rewound_unclosed_tag = false;
    let mut tag_start = 0usize;
    let mut tag_closing = false;
    let mut tag_name_start = 0usize;
    let mut tag_name_end: Option<usize> = None;
    let mut tag_last_slash = false;
    let mut template_depth = 0usize;
    let mut svg_depth = 0usize;
    let mut sink = TextSink::new(max_text_bytes);

    let mut pos = 0usize;
    loop {
        if sink.full {
            break;
        }
        if pos >= html.len() {
            // If an unclosed attribute quote swallowed the rest of the document and a `>`
            // exists ahead, rewind ONCE with quote handling disabled so visible text after
            // the broken tag is still recovered in linear time.
            if !rewound_unclosed_tag
                && honor_quotes
                && matches!(state, State::Tag(_))
                && html[tag_start..].contains('>')
            {
                rewound_unclosed_tag = true;
                honor_quotes = false;
                state = State::Text;
                pos = tag_start;
                continue;
            }
            break;
        }

        // Fast-skip over dropped regions in O(1) slice scans.
        let fast_needle = match state {
            State::Skip { matched: 0, .. } => Some('<'),
            State::Comment { dashes: 0 } => Some('-'),
            State::Bogus => Some('>'),
            _ => None,
        };
        if let Some(needle) = fast_needle {
            match html[pos..].find(needle) {
                Some(rel) => pos += rel,
                None => {
                    pos = html.len();
                    continue;
                }
            }
        }

        let Some(c) = html[pos..].chars().next() else {
            break;
        };
        let char_start = pos;
        pos += c.len_utf8();

        let hidden = template_depth > 0 || svg_depth > 0;
        let mut reprocess = true;
        while reprocess && !sink.full {
            reprocess = false;
            match state {
                State::Text => match c {
                    '<' => {
                        tag_start = char_start;
                        state = State::TagOpen;
                    }
                    '&' => {
                        entity_buf.clear();
                        state = State::Entity;
                    }
                    _ => {
                        if !hidden {
                            sink.push_char(c);
                        }
                    }
                },
                State::Entity => {
                    if c == ';' {
                        state = State::Text;
                        if !hidden {
                            emit_decoded_entity(&entity_buf, true, &mut sink);
                        }
                    } else if entity_buf.len() < MAX_ENTITY_NAME_BYTES
                        && (c.is_ascii_alphanumeric() || (c == '#' && entity_buf.is_empty()))
                    {
                        entity_buf.push(c);
                    } else {
                        state = State::Text;
                        if !hidden {
                            // `?a=1&copy=2` is a query parameter, not `©`.
                            if c == '=' {
                                emit_entity_source(&entity_buf, false, &mut sink);
                            } else {
                                emit_decoded_entity(&entity_buf, false, &mut sink);
                            }
                        }
                        reprocess = true;
                    }
                }
                State::TagOpen => {
                    let prefix = &html[tag_start..char_start];
                    match (prefix, c) {
                        ("<", _) if c.is_ascii_alphabetic() => {
                            tag_closing = false;
                            tag_name_start = char_start;
                            tag_name_end = None;
                            tag_last_slash = false;
                            state = State::Tag(TagPart::Names);
                        }
                        ("</", _) if c.is_ascii_alphabetic() => {
                            tag_closing = true;
                            tag_name_start = char_start;
                            tag_name_end = None;
                            tag_last_slash = false;
                            state = State::Tag(TagPart::Names);
                        }
                        ("<", '/' | '!') | ("<!", '-' | '[') => {
                            // Stay in TagOpen until we distinguish comment, CDATA, closing tag, or bogus.
                        }
                        ("<!-", '-') => {
                            // `<!-->` and `<!--->` are valid empty HTML5 comments.
                            state = State::Comment { dashes: 2 };
                        }
                        (p, ch) if is_cdata_prefix(p, ch) => {
                            if p.len() + 1 == "<![CDATA[".len() {
                                state = State::Cdata { brackets: 0 };
                            }
                        }
                        ("<", '?') => {
                            state = State::Bogus;
                        }
                        // A lone `<`, as in `a < b` or `x < 3`, is literal text.
                        ("<", _) => {
                            if !hidden {
                                sink.push_char('<');
                            }
                            state = State::Text;
                            reprocess = true;
                        }
                        (_, '>') => {
                            state = State::Text;
                        }
                        _ => {
                            state = State::Bogus;
                        }
                    }
                }
                State::Tag(part) => {
                    let quoted = honor_quotes && matches!(part, TagPart::Quoted(_));
                    if c == '>' && !quoted {
                        let name_end = tag_name_end.unwrap_or(char_start);
                        let raw_name = &html[tag_name_start..name_end];
                        let self_closing = part == TagPart::Names && tag_last_slash;
                        state = finish_tag(
                            raw_name,
                            tag_closing,
                            self_closing,
                            mode,
                            &mut template_depth,
                            &mut svg_depth,
                            &mut sink,
                        );
                    } else {
                        if part == TagPart::Names {
                            if tag_name_end.is_none() && (c.is_whitespace() || c == '/' || c == '=')
                            {
                                tag_name_end = Some(char_start);
                            }
                            tag_last_slash = c == '/';
                        }
                        state = State::Tag(match part {
                            TagPart::Names if c == '=' => TagPart::ValueStart,
                            TagPart::ValueStart if c == '"' || c == '\'' => TagPart::Quoted(c),
                            TagPart::ValueStart if !c.is_whitespace() => TagPart::Unquoted,
                            TagPart::Unquoted if c.is_whitespace() => {
                                tag_last_slash = false;
                                TagPart::Names
                            }
                            TagPart::Quoted(quote) if c == quote => {
                                tag_last_slash = false;
                                TagPart::Names
                            }
                            unchanged => unchanged,
                        });
                    }
                }
                State::Bogus => {
                    if c == '>' {
                        state = State::Text;
                    }
                }
                State::Comment { dashes } => {
                    state = match c {
                        '-' => State::Comment {
                            dashes: dashes.saturating_add(1),
                        },
                        '>' if dashes >= 2 => State::Text,
                        _ => State::Comment { dashes: 0 },
                    };
                }
                State::Cdata { brackets } => {
                    state = match c {
                        ']' => {
                            if brackets >= 2 {
                                if !hidden {
                                    sink.push_char(']');
                                }
                                State::Cdata { brackets: 2 }
                            } else {
                                State::Cdata {
                                    brackets: brackets + 1,
                                }
                            }
                        }
                        '>' if brackets >= 2 => State::Text,
                        _ => {
                            if !hidden {
                                for _ in 0..brackets {
                                    sink.push_char(']');
                                }
                                sink.push_char(c);
                            }
                            State::Cdata { brackets: 0 }
                        }
                    };
                }
                State::Skip { name, matched } => {
                    state = consume_skipped(c, name, matched);
                }
            }
        }
    }

    let hidden = template_depth > 0 || svg_depth > 0;
    if !sink.full && !hidden {
        match state {
            State::Entity => emit_decoded_entity(&entity_buf, false, &mut sink),
            State::Tag(_) => sink.push_text(&html[tag_start..]),
            State::TagOpen => {
                let tail = &html[tag_start..];
                if !tail.starts_with("<!") && !tail.starts_with("</") {
                    sink.push_text(tail);
                }
            }
            State::Cdata { brackets } => {
                for _ in 0..brackets {
                    sink.push_char(']');
                }
            }
            State::Text | State::Bogus | State::Comment { .. } | State::Skip { .. } => {}
        }
    }

    sink.finish()
}

fn is_cdata_prefix(prefix: &str, next: char) -> bool {
    const TARGET: &[u8] = b"<![CDATA[";
    if prefix.len() < 3 || prefix.len() >= TARGET.len() || !next.is_ascii() {
        return false;
    }
    prefix
        .as_bytes()
        .eq_ignore_ascii_case(&TARGET[..prefix.len()])
        && (next as u8).eq_ignore_ascii_case(&TARGET[prefix.len()])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagPart {
    Names,
    ValueStart,
    Unquoted,
    Quoted(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    Entity,
    TagOpen,
    Tag(TagPart),
    Bogus,
    Comment { dashes: usize },
    Cdata { brackets: usize },
    Skip { name: &'static str, matched: usize },
}

fn consume_skipped(c: char, name: &'static str, matched: usize) -> State {
    let expected = b"</"
        .iter()
        .chain(name.as_bytes())
        .nth(matched)
        .map(|&b| char::from(b));
    match expected {
        Some(expected) if c.eq_ignore_ascii_case(&expected) => State::Skip {
            name,
            matched: matched + 1,
        },
        None if c == '>' => State::Text,
        None if c.is_whitespace() || c == '/' => State::Bogus,
        _ => State::Skip {
            name,
            matched: usize::from(c == '<'),
        },
    }
}

fn finish_tag(
    raw_name: &str,
    is_closing: bool,
    self_closing: bool,
    mode: MarkupMode,
    template_depth: &mut usize,
    svg_depth: &mut usize,
    sink: &mut TextSink,
) -> State {
    let mut name_buf = [0u8; MAX_TAG_NAME_BYTES];
    let name_len = raw_name.len().min(MAX_TAG_NAME_BYTES);
    for (dst, &src) in name_buf[..name_len]
        .iter_mut()
        .zip(raw_name.as_bytes()[..name_len].iter())
    {
        *dst = src.to_ascii_lowercase();
    }
    let name = std::str::from_utf8(&name_buf[..name_len]).unwrap_or("");

    // HTML5 ignores the self-closing `/` flag on non-foreign raw-text and template elements,
    // so `<script/>alert(1)</script>` executes as script in browsers and must never leak text.
    // Only honor XML self-closing syntax on these tags when parsing XHTML chapters.
    let honor_html_self_closing = mode == MarkupMode::Xhtml;

    let raw_skip = match name {
        "script" => Some("script"),
        "style" => Some("style"),
        "noscript" => Some("noscript"),
        _ => None,
    };
    if let Some(skip_name) = raw_skip
        && !is_closing
        && !(honor_html_self_closing && self_closing)
    {
        return State::Skip {
            name: skip_name,
            matched: 0,
        };
    }

    if name == "template" {
        if is_closing {
            *template_depth = template_depth.saturating_sub(1);
        } else if !(honor_html_self_closing && self_closing) {
            *template_depth = template_depth.saturating_add(1);
        }
        return State::Text;
    }

    if name == "svg" {
        if is_closing {
            *svg_depth = svg_depth.saturating_sub(1);
        } else if !self_closing {
            *svg_depth = svg_depth.saturating_add(1);
        }
        return State::Text;
    }

    if *template_depth == 0 && *svg_depth == 0 {
        sink.tag(name, is_closing);
    }
    State::Text
}

fn emit_decoded_entity(name: &str, has_semicolon: bool, sink: &mut TextSink) {
    if let Some((first, second)) = decode_html_entity(name, has_semicolon) {
        sink.push_char(first);
        if let Some(second) = second {
            sink.push_char(second);
        }
    } else {
        emit_entity_source(name, has_semicolon, sink);
    }
}

fn emit_entity_source(name: &str, has_semicolon: bool, sink: &mut TextSink) {
    sink.push_char('&');
    sink.push_text(name);
    if has_semicolon {
        sink.push_char(';');
    }
}

/// Decodes an HTML entity given without `&` and `;`.
fn decode_html_entity(name: &str, has_semicolon: bool) -> Option<(char, Option<char>)> {
    if let Some(number) = name.strip_prefix('#') {
        return decode_numeric_entity(number).map(|c| (c, None));
    }
    let (first, second) = if has_semicolon {
        let mut key = String::with_capacity(name.len() + 1);
        key.push_str(name);
        key.push(';');
        *NAMED_ENTITIES.get(key.as_str())?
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

/// Plain-text layout sink that preserves block boundaries, list lines, table cell
/// separators, and `<pre>` indentation while collapsing runs of HTML source whitespace.
struct TextSink {
    out: String,
    limit: usize,
    full: bool,
    tag_breaks: usize,
    space: bool,
    cell_separators: usize,
    in_row: bool,
    row_has_text: bool,
    at_cell_edge: bool,
    pre: Option<String>,
}

impl TextSink {
    fn new(limit: usize) -> Self {
        Self {
            out: String::new(),
            limit,
            full: false,
            tag_breaks: 0,
            space: false,
            cell_separators: 0,
            in_row: false,
            row_has_text: false,
            at_cell_edge: false,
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
        } else if c.is_whitespace() {
            self.space = true;
        } else {
            self.flush_separators();
            self.append(c.encode_utf8(&mut [0; 4]));
            self.row_has_text = true;
            self.at_cell_edge = false;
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
            match self.tag_breaks {
                0 if self.space && self.cell_separators == 0 => self.append(" "),
                0 => {}
                1 => self.append("\n"),
                _ => self.append("\n\n"),
            }
        }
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
        if self.row_has_text {
            self.tag_breaks = 0;
        }
        if !is_closing {
            self.cell_separators += 1;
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
        if name == "br" || (!at_line_start && (name == "tr" || breaks_around(name) > 0)) {
            self.push_pre_char('\n');
        } else if !at_line_start && !is_closing && matches!(name, "td" | "th") {
            self.push_pre_char(' ');
        }
    }

    fn end_pre(&mut self) {
        let Some(pre) = self.pre.take() else {
            return;
        };
        let code = pre.trim_start_matches('\n').trim_end();
        if code.is_empty() {
            return;
        }
        let breaks = if self.out.is_empty() {
            0
        } else {
            self.tag_breaks.max(2)
        };
        let available = self.limit.saturating_sub(self.out.len() + breaks);
        let kept = &code[..code.floor_char_boundary(available)];
        self.full |= kept.len() < code.len();
        if kept.is_empty() {
            return;
        }
        self.out.push_str(&"\n\n"[..breaks]);
        self.out.push_str(kept);
        self.clear_separators();
        self.tag_breaks = 2;
        self.row_has_text = true;
    }

    fn finish(mut self) -> (String, bool) {
        self.end_pre();
        self.out.truncate(self.out.trim_end().len());
        (self.out, self.full)
    }
}

/// Line breaks around block elements: 2 for paragraph-level blocks, 1 for line-level blocks,
/// 0 for inline elements.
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

    #[test]
    fn strips_scripts_styles_noscript_templates_comments_and_decodes_entities() {
        let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>Guide &amp; Spec</title>
  <style>.hidden { color: red; /* secret_style_marker */ }</style>
  <script>const secret_script_marker = "<p>fake</p>";</script>
</head>
<body>
  <!-- secret_comment_marker -->
  <noscript><p>secret_noscript_marker</p></noscript>
  <template><div>secret_template_outer <template><p>nested</p></template> still_hidden</div></template>
  <svg><text>secret_svg_marker</text></svg>
  <h1>Overview</h1>
  <p>Copyright &copy; 2026 &mdash; it&rsquo;s &ldquo;clean&rdquo;&hellip; &#x20AC;5 &#151; ok</p>
  <p>See the
    <a href="/docs">documentation</a>
    for <em>un</em>believable speed.
  </p>
  <ul>
    <li>First item</li>
    <li>Second item</li>
  </ul>
  <table>
    <tr><th>Metric</th><th>Value</th></tr>
    <tr><td>Latency</td><td>12ms</td></tr>
  </table>
</body>
</html>"#;

        let text = strip_html_to_text(html);
        for forbidden in [
            "secret_style_marker",
            "secret_script_marker",
            "secret_comment_marker",
            "secret_noscript_marker",
            "secret_template_outer",
            "still_hidden",
            "secret_svg_marker",
            "<html",
            "<body",
            "<p>",
        ] {
            assert!(
                !text.contains(forbidden),
                "leaked {forbidden:?} in:\n{text}"
            );
        }
        assert!(text.contains("Guide & Spec"), "got:\n{text}");
        assert!(text.contains("Overview"), "got:\n{text}");
        assert!(
            text.contains("Copyright © 2026 — it’s “clean”… €5 — ok"),
            "got:\n{text}"
        );
        assert!(
            text.contains("See the documentation for unbelievable speed."),
            "got:\n{text}"
        );
        assert!(text.contains("First item\nSecond item"), "got:\n{text}");
        assert!(
            text.contains("Metric | Value\nLatency | 12ms"),
            "got:\n{text}"
        );
    }

    #[test]
    fn handles_cdata_unclosed_quotes_and_script_attribute_slashes() {
        assert_eq!(
            strip_html_to_text("<p><![CDATA[a < b & c > d]]]></p>"),
            "a < b & c > d]"
        );
        assert_eq!(
            strip_html_to_text(r#"<p>a</p><a href="x>b</a> c"#),
            "a\n\nb c"
        );
        assert_eq!(
            strip_html_to_text("a<script src=/x/>hidden</script>b"),
            "ab"
        );
        assert_eq!(strip_html_to_text("a<!-->b<!--->c<!-- -- x -->d"), "abcd");
        assert_eq!(
            strip_html_to_text("?a=1&copy=2&bogus;&amp;lt;"),
            "?a=1&copy=2&bogus;&lt;"
        );
    }

    #[test]
    fn preserves_pre_indentation_and_enforces_output_budget() {
        let html = "<p>Intro</p><pre><code>fn main() {\n    println!(&quot;hi&quot;);\n}</code></pre><p>Outro</p>";
        let text = strip_html_to_text(html);
        assert_eq!(
            text,
            "Intro\n\nfn main() {\n    println!(\"hi\");\n}\n\nOutro"
        );

        let (cut, truncated) = strip_html_to_text_bounded(html, 20);
        assert!(truncated);
        assert!(cut.len() <= 20);
    }

    #[test]
    fn adversarial_malformed_html_runs_in_linear_time() {
        let limit = if cfg!(debug_assertions) {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(150)
        };
        const SIZE: usize = 256 * 1024;
        for unit in [
            "<",
            "<a ",
            "<a b='",
            "<a b='>",
            "<!--",
            "<![CDATA[",
            "<script>",
            "<template>",
            "&amp",
            "<td>",
        ] {
            let input = unit.repeat(SIZE / unit.len());
            let started = Instant::now();
            let _ = strip_html_to_text(&input);
            assert!(
                started.elapsed() < limit,
                "slow HTML strip for {unit:?}: {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn html5_mode_never_self_closes_rawtext_or_template_tags_while_xhtml_mode_does() {
        // HTML5 ignores `/` on non-foreign rawtext & template tags, so script/style/noscript/template
        // bodies must never leak into indexed text.
        assert_eq!(
            strip_html_to_text("<script/>alert(1)</script><p>safe</p>"),
            "safe"
        );
        assert_eq!(
            strip_html_to_text(r#"<script src="app.js" />alert(1)</script><p>safe</p>"#),
            "safe"
        );
        assert_eq!(
            strip_html_to_text("<style/>.secret{color:red}</style><p>safe</p>"),
            "safe"
        );
        assert_eq!(
            strip_html_to_text("<noscript/>hidden_noscript</noscript><p>safe</p>"),
            "safe"
        );
        assert_eq!(
            strip_html_to_text("<template/>hidden_template</template><p>safe</p>"),
            "safe"
        );
        // Foreign <svg/> remains self-closing in HTML5.
        assert_eq!(strip_html_to_text("<svg/><p>visible</p>"), "visible");

        // XHTML mode (EPUB chapters) honors XML self-closing syntax on <script/> and <style/>.
        let xhtml = r#"<html xmlns="http://www.w3.org/1999/xhtml">
<head><script src="reader.js"/><style type="text/css"/></head>
<body><p>Chapter content</p></body>
</html>"#;
        let (extracted, truncated) = strip_xhtml_to_text_bounded(xhtml, MAX_EXTRACTED_TEXT_BYTES);
        assert!(!truncated);
        assert_eq!(extracted, "Chapter content");
    }
}
