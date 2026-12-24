//! Finds formulas in Markdown text without mistaking prices, code and links for math.

use std::ops::Range;

use crate::markdown::inline_math_limit;

use super::ast::{MathSegment, MathSpan};
use super::parse_latex;

/// Scans `text` in `O(N)` time and locates inline (`$...$`, `\(...\)`) and display (`$$...$$`,
/// `\[...\]`) math spans while skipping code spans, fenced code, escaped `\$`, and currency
/// literals such as `$100` or `$50 and $100`.
///
/// `\[` and `\(` are also CommonMark escapes for literal brackets. A `\[...\]` pair counts as
/// math only when it stands alone on its line(s) or its content looks like LaTeX, and a
/// `\(...\)` pair counts unless its content reads as ordinary words, or follows a name as in
/// `f\(x\)`. Neither is math in a web address. A display delimiter whose partner is in another
/// list item or behind a code fence is text.
#[must_use]
pub fn find_math_spans(text: &str) -> Vec<MathSpan> {
    scan_math_and_code(text).math
}

/// Result of one scan over prose: math spans and code regions, each in source order.
/// The two sets never overlap.
pub(super) struct ProseScan {
    pub(super) math: Vec<MathSpan>,
    /// Byte ranges of code spans and fenced code, delimiters included.
    pub(super) code: Vec<Range<usize>>,
}

pub(super) fn scan_math_and_code(text: &str) -> ProseScan {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut spans = Vec::new();
    let mut code = Vec::new();
    let mut i = 0usize;
    // End of the last web address in the text, whose `\(` and `\[` are always escapes.
    let mut address_end = 0usize;

    while i < n {
        // Skip fenced code nested in a list or blockquote (top-level fences are separate blocks).
        if matches!(bytes[i], b'`' | b'~')
            && let Some(fence_end) = fenced_code_end(text, i)
        {
            code.push(i..fence_end);
            i = fence_end;
            continue;
        }

        // Skip inline code spans (`...` or ```...```) so `$x$` inside backticks is untouched.
        if bytes[i] == b'`' {
            let tick_start = i;
            let tick_len = byte_run_len(bytes, i);
            i += tick_len;
            // An unclosed backtick run is plain text; advance past just the opening run.
            if let Some(close_end) = find_closing_backticks(bytes, i, tick_len) {
                code.push(tick_start..close_end);
                i = close_end;
            }
            continue;
        }

        // Handle backslash escapes, `\[...\]` display math, and `\(...\)` inline math.
        // Escapes are consumed in pairs, so a backslash seen here is never itself escaped.
        if bytes[i] == b'\\' {
            let follows_math = spans.last().is_some_and(|span: &MathSpan| span.end == i);
            if i >= address_end
                && let Some(span) = match_backslash_math(text, i, follows_math)
                && inline_math_limit(text, i, span.content_end).is_none()
            {
                i = span.end;
                spans.push(span);
                continue;
            }
            // Skip escaped byte (if ASCII) or just the backslash.
            i += 1;
            if i < n && bytes[i].is_ascii() {
                i += 1;
            }
            continue;
        }

        // The address of a link holds no math, whatever its characters look like.
        if bytes[i] == b']'
            && let Some(end) = link_address_end(bytes, i + 1)
        {
            i = end;
            continue;
        }
        if bytes[i] == b':' && i >= address_end && bytes[i..].starts_with(b"://") {
            address_end = i + bytes[i..]
                .iter()
                .take_while(|&&b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>' | b'`' | b'|'))
                .count();
        }

        // Handle `$$...$$` display math or `$...$` inline math.
        if bytes[i] == b'$' {
            if i + 1 < n && bytes[i + 1] == b'$' {
                if let Some(content_end) = find_closing_double_dollar(bytes, i + 2)
                    && inline_math_limit(text, i, content_end).is_none()
                {
                    let close_end = content_end + 2;
                    spans.push(MathSpan {
                        display: true,
                        start: i,
                        end: close_end,
                        content_start: i + 2,
                        content_end,
                    });
                    i = close_end;
                    continue;
                }
                // Unclosed `$$`: advance past both dollars as plain text.
                i += 2;
                continue;
            }

            // Candidate single `$` inline math opener.
            if can_open_inline_dollar(text, i) {
                match scan_closing_inline_dollar(text, i + 1) {
                    InlineScanOutcome::Closed(close_idx) => {
                        spans.push(MathSpan {
                            display: false,
                            start: i,
                            end: close_idx + 1,
                            content_start: i + 1,
                            content_end: close_idx,
                        });
                        i = close_idx + 1;
                        continue;
                    }
                    InlineScanOutcome::AbortedAt(next_dollar) => {
                        // Treat earlier `$` as currency/plain text and continue from `next_dollar`.
                        i = next_dollar;
                        continue;
                    }
                    InlineScanOutcome::Unclosed => {
                        i += 1;
                        continue;
                    }
                }
            }
        }

        // Advance to next UTF-8 character boundary.
        i = next_char_boundary(text, i);
    }

    ProseScan { math: spans, code }
}

/// Splits `text` into alternating [`MathSegment::Text`], [`MathSegment::InlineMath`], and
/// [`MathSegment::DisplayMath`] segments.
///
/// Blockquote markers (`>`) that prefix the continuation lines of a quoted expression belong to
/// the Markdown container, so they are removed from the math before it is parsed.
#[must_use]
pub fn split_inline_math(text: &str) -> Vec<MathSegment> {
    let spans = find_math_spans(text);
    if spans.is_empty() {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![MathSegment::Text(text.to_owned())]
        };
    }

    let mut out = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor = 0usize;

    for span in spans {
        if span.start > cursor
            && let Some(prefix) = text.get(cursor..span.start)
            && !prefix.is_empty()
        {
            out.push(MathSegment::Text(prefix.to_owned()));
        }
        let raw = math_source_without_quote_markers(text, &span);
        let parsed = parse_latex(&raw);
        if span.display {
            out.push(MathSegment::DisplayMath { raw, parsed });
        } else {
            out.push(MathSegment::InlineMath { raw, parsed });
        }
        cursor = span.end;
    }

    if cursor < text.len()
        && let Some(tail) = text.get(cursor..)
        && !tail.is_empty()
    {
        out.push(MathSegment::Text(tail.to_owned()));
    }

    out
}

// ---------------------------------------------------------------------------
// Inline / Display Math Scanner Helpers
// ---------------------------------------------------------------------------

enum InlineScanOutcome {
    Closed(usize),
    AbortedAt(usize),
    Unclosed,
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut j = idx;
    while j > 0 && bytes[j - 1] == b'\\' {
        backslashes += 1;
        j -= 1;
    }
    backslashes % 2 == 1
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut next = idx + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next
}

pub(super) fn floor_char_boundary(s: &str, max_bytes: usize) -> &str {
    if max_bytes >= s.len() {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

fn find_closing_backticks(bytes: &[u8], start: usize, tick_len: usize) -> Option<usize> {
    let n = bytes.len();
    let mut i = start;
    while i < n {
        if bytes[i] == b'`' {
            let mut run = 0usize;
            while i < n && bytes[i] == b'`' {
                run += 1;
                i += 1;
            }
            if run == tick_len {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn find_closing_double_dollar(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i + 1 < bytes.len() {
        match bytes[i] {
            // Code spans bind tighter than math, so math never reaches into one.
            b'`' => return None,
            b'\\' => i += 2,
            b'$' if bytes[i + 1] == b'$' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Length of the run of bytes equal to `bytes[start]` beginning at `start`.
fn byte_run_len(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .take_while(|&&b| b == bytes[start])
        .count()
}

/// Returns `true` if only indentation, blockquote markers, and list markers precede `idx` on
/// its line.
fn has_only_container_prefix(bytes: &[u8], idx: usize) -> bool {
    let is_prefix_byte = |b: &u8| {
        b.is_ascii_digit() || matches!(b, b' ' | b'\t' | b'>' | b'-' | b'+' | b'*' | b'.' | b')')
    };
    bytes[..idx]
        .iter()
        .rev()
        .take_while(|&&b| b != b'\n')
        .all(is_prefix_byte)
}

/// If a code fence opens at `start`, returns the end of the fenced code (the end of `text`
/// when the fence is unclosed, as in a message that is still streaming).
fn fenced_code_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let fence = bytes[start];
    // Checked before the run is counted, so that a long run of `~` in a line is not counted again
    // from each of its characters.
    if !has_only_container_prefix(bytes, start) {
        return None;
    }
    let fence_len = byte_run_len(bytes, start);
    if fence_len < 3 {
        return None;
    }
    let mut lines = text[start + fence_len..].split_inclusive('\n');
    let info = lines.next().unwrap_or("");
    // A backtick after a backtick fence means this is an inline code span instead.
    if fence == b'`' && info.contains('`') {
        return None;
    }
    let mut end = start + fence_len + info.len();
    for line in lines {
        end += line.len();
        let body = line
            .trim_start_matches([' ', '\t', '>'])
            .trim_end()
            .as_bytes();
        if body.len() >= fence_len && body.iter().all(|&b| b == fence) {
            break;
        }
    }
    Some(end)
}

/// If `start` is right behind the `]` of an inline link or image, returns the end of its address.
fn link_address_end(bytes: &[u8], start: usize) -> Option<usize> {
    // The Markdown parser allows this many nested parentheses. The limit also keeps the scan
    // linear for many `](` without an end.
    const MAX_NESTED_PARENS: usize = 32;

    let is_space = |b: &&u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    if bytes.get(start) != Some(&b'(') {
        return None;
    }
    let mut i = start + 1;
    i += bytes[i..].iter().take_while(is_space).count();
    let address_start = i;
    let in_angle_brackets = bytes.get(i) == Some(&b'<');
    if in_angle_brackets {
        i += 1;
    }
    let mut nested_parens = 0usize;
    loop {
        match *bytes.get(i)? {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 1,
            b'\n' | b'<' if in_angle_brackets => return None,
            b'>' if in_angle_brackets => {
                i += 1;
                break;
            }
            _ if in_angle_brackets => {}
            b'(' if nested_parens == MAX_NESTED_PARENS => return None,
            b'(' => nested_parens += 1,
            b')' if nested_parens == 0 => break,
            b')' => nested_parens -= 1,
            b if b.is_ascii_whitespace() => break,
            _ => {}
        }
        i += 1;
    }
    // Only a title can stand between the address and the closing parenthesis.
    let next = bytes[i..].iter().find(|b| !is_space(b))?;
    let has_title = bytes[i].is_ascii_whitespace() && matches!(next, b'"' | b'\'' | b'(');
    (i > address_start && nested_parens == 0 && (*next == b')' || has_title)).then_some(i)
}

/// Returns `true` if the text before `start` ends in a name, code, or another pair of brackets,
/// so that a parenthesis at `start` holds arguments, as in `f(x)`. Emphasis is looked through.
fn follows_name(bytes: &[u8], start: usize) -> bool {
    bytes[..start]
        .iter()
        .rev()
        .find(|b| **b != b'*')
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'`' | b')' | b']'))
}

/// Matches `\[...\]` or `\(...\)` math opening at the backslash at `start`. `follows_math` tells
/// that another expression ends there.
fn match_backslash_math(text: &str, start: usize, follows_math: bool) -> Option<MathSpan> {
    let bytes = text.as_bytes();
    let (display, close) = match bytes.get(start + 1) {
        Some(b'[') => (true, b']'),
        Some(b'(') => (false, b')'),
        _ => return None,
    };
    let content_start = start + 2;
    let content_end = find_closing_backslash_delimiter(bytes, content_start, close)?;
    let end = content_end + 2;
    let content = &text[content_start..content_end];
    if content.trim().is_empty() {
        return None;
    }
    let is_math = if display {
        stands_alone(bytes, start, end)
            || has_latex_syntax(content)
            || (content.contains('=') && !has_prose_word(content))
    } else {
        has_latex_syntax(content)
            || ((content.contains('=') || !has_prose_word(content))
                && (follows_math || !follows_name(bytes, start)))
    };
    is_math.then_some(MathSpan {
        display,
        start,
        end,
        content_start,
        content_end,
    })
}

/// Finds the backslash of the `\]` or `\)` that closes math whose content begins at `start`.
///
/// The search gives up at the next `\[` or `\(`: these cannot nest, and stopping there keeps
/// the whole scan linear because every opener only looks as far as the one after it. It also
/// gives up at a backtick, since code binds tighter than math, and inline math ends at a
/// blank line just like `$...$`.
fn find_closing_backslash_delimiter(bytes: &[u8], start: usize, close: u8) -> Option<usize> {
    let mut i = start;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'`' => return None,
            b'\\' => match bytes[i + 1] {
                next if next == close => return Some(i),
                b'[' | b'(' => return None,
                _ => i += 2,
            },
            b'\n'
                if close == b')'
                    && (bytes[i + 1] == b'\n' || bytes[i + 1..].starts_with(b"\r\n")) =>
            {
                return None;
            }
            _ => i += 1,
        }
    }
    None
}

/// Returns `true` if `start..end` is a block of its own: nothing but whitespace shares its
/// first and last line, except for the markers of a quote. A block of several lines may also begin
/// right after a list marker, whereas a single line there is more likely an escaped checkbox
/// (`- \[x\]`).
fn stands_alone(bytes: &[u8], start: usize, end: usize) -> bool {
    let is_inline_space = |b: &&u8| matches!(b, b' ' | b'\t' | b'\r');
    let before = bytes[..start]
        .iter()
        .rev()
        .find(|b| !is_inline_space(b) && **b != b'>');
    let after = bytes[end..].iter().find(|b| !is_inline_space(b));
    let opens_block = matches!(before, None | Some(b'\n'))
        || (bytes[start..end].contains(&b'\n') && has_only_container_prefix(bytes, start));
    opens_block && matches!(after, None | Some(b'\n'))
}

/// Returns `true` if `content` holds a LaTeX command, superscript, or subscript, as opposed to
/// escaped punctuation (`\_`), a footnote label (`^1`), a URL, or a `snake_case` name.
fn has_latex_syntax(content: &str) -> bool {
    // Dollar math inside escaped brackets is its own span, unless it sits in a `\text{...}`.
    if content.contains("://") || (content.contains('$') && !content.contains(r"\text")) {
        return false;
    }
    let bytes = content.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let next = bytes.get(i + 1);
        let has_base = i > 0 && !bytes[i - 1].is_ascii_whitespace();
        let has_script = next.is_some_and(|b| !b.is_ascii_whitespace());
        match bytes[i] {
            b'\\' => {
                if next.is_some_and(u8::is_ascii_alphabetic) {
                    return true;
                }
                i += 2;
                continue;
            }
            b'^' if has_base && has_script => return true,
            b'_' if has_base && has_script => {
                let is_word = |b: &&u8| b.is_ascii_alphanumeric();
                let base_len = bytes[..i].iter().rev().take(3).take_while(is_word).count();
                let sub_len = bytes[i + 1..].iter().take(3).take_while(is_word).count();
                if next == Some(&b'{') || (base_len < 3 && sub_len < 3) {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Returns `true` if `content` has a run of three or more letters that is not all uppercase.
/// Products of variables (`xy`) and point names (`ABC`) do not count as words.
fn has_prose_word(content: &str) -> bool {
    content
        .split(|c: char| !c.is_alphabetic())
        .any(|run| run.chars().count() >= 3 && !run.chars().all(char::is_uppercase))
}

fn can_open_inline_dollar(text: &str, idx: usize) -> bool {
    let bytes = text.as_bytes();
    if is_escaped(bytes, idx) {
        return false;
    }
    // Must have a following character that is not whitespace and not `$`.
    let Some(&next) = bytes.get(idx + 1) else {
        return false;
    };
    !matches!(next, b' ' | b'\t' | b'\n' | b'\r' | b'$')
}

fn can_close_inline_dollar(text: &str, idx: usize) -> bool {
    let bytes = text.as_bytes();
    if idx == 0 || is_escaped(bytes, idx) {
        return false;
    }
    // Closing `$` cannot be immediately preceded by whitespace or an opening `(`.
    let prev = bytes[idx - 1];
    if matches!(prev, b' ' | b'\t' | b'\n' | b'\r' | b'(') {
        return false;
    }
    // Closing `$` cannot be immediately followed by an ASCII digit (protects `$50-$100`, `($50)($100)`).
    if let Some(&next) = bytes.get(idx + 1)
        && next.is_ascii_digit()
    {
        return false;
    }
    true
}

fn scan_closing_inline_dollar(text: &str, start: usize) -> InlineScanOutcome {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = start;

    while i < n {
        // Inline math cannot span across a blank line.
        if bytes[i] == b'\n' {
            if bytes.get(i + 1) == Some(&b'\n')
                || (bytes.get(i + 1) == Some(&b'\r') && bytes.get(i + 2) == Some(&b'\n'))
            {
                return InlineScanOutcome::Unclosed;
            }
            i += 1;
            continue;
        }

        if bytes[i] == b'\\' {
            i += 1;
            if i < n && bytes[i].is_ascii() {
                i += 1;
            }
            continue;
        }

        // Code spans bind tighter than math, so math never reaches into one.
        if bytes[i] == b'`' {
            return InlineScanOutcome::Unclosed;
        }

        if bytes[i] == b'$' {
            // Double dollar `$$` aborts an open single-dollar candidate so `$$...$$` can match.
            if bytes.get(i + 1) == Some(&b'$') {
                return InlineScanOutcome::AbortedAt(i);
            }
            if can_close_inline_dollar(text, i) {
                return InlineScanOutcome::Closed(i);
            }
            // Unescaped `$` that is not a valid closer (e.g. `$50 and $100`, `$50 to $x$`):
            // abort the earlier candidate and re-evaluate starting at this `$`.
            return InlineScanOutcome::AbortedAt(i);
        }

        i += 1;
    }

    InlineScanOutcome::Unclosed
}

/// Returns the LaTeX source of `span` without the blockquote markers that prefix its
/// continuation lines.
///
/// At most as many markers are removed per line as precede the opening delimiter on its own
/// line, so a relation such as `> > b` inside a single-level quote keeps its second `>`.
#[must_use]
pub fn math_source_without_quote_markers(text: &str, span: &MathSpan) -> String {
    let content = span.content(text);
    // Checked first so that many single-line spans on one long line stay `O(N)` overall.
    let Some((first_line, continuation)) = content.split_once('\n') else {
        return content.to_owned();
    };

    let before_span = text.get(..span.start).unwrap_or("");
    let opener_line_prefix = before_span
        .rsplit_once('\n')
        .map_or(before_span, |(_, line)| line);
    let (quote_depth, _) = strip_quote_markers(opener_line_prefix, usize::MAX);
    if quote_depth == 0 {
        return content.to_owned();
    }

    let mut out = String::with_capacity(content.len());
    out.push_str(first_line);
    for line in continuation.split('\n') {
        out.push('\n');
        out.push_str(strip_quote_markers(line, quote_depth).1);
    }
    out
}

/// Strips up to `max_depth` leading blockquote markers (each with its optional following space)
/// and returns how many were removed together with the rest of the line.
///
/// Any indentation is accepted before a marker because quotes nested in list items are indented.
fn strip_quote_markers(line: &str, max_depth: usize) -> (usize, &str) {
    let mut rest = line;
    let mut depth = 0usize;
    while depth < max_depth
        && let Some(after) = rest.trim_start_matches([' ', '\t']).strip_prefix('>')
    {
        rest = after.strip_prefix(' ').unwrap_or(after);
        depth += 1;
    }
    (depth, rest)
}

/// Appends non-math, non-code Markdown, writing every literal dollar as `$`, or as `\$` when
/// `escape_dollars` is set. All other escapes are kept for the Markdown parser.
pub(super) fn push_prose(out: &mut String, text: &str, escape_dollars: bool) {
    let dollar = if escape_dollars { r"\$" } else { "$" };
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '$' => out.push_str(dollar),
            '\\' => {
                if chars.next_if_eq(&'$').is_some() {
                    out.push_str(dollar);
                } else {
                    out.push('\\');
                    // Consume the pair so that `\\$` stays an escaped backslash and a dollar.
                    out.extend(chars.next_if_eq(&'\\'));
                }
            }
            _ => out.push(ch),
        }
    }
}

/// Backslash-escapes every character that inline Markdown (GFM plus dollar math) could
/// interpret, so that rendered math survives Markdown parsing as literal text.
pub(super) fn escape_markdown(plain: &str) -> String {
    let mut out = String::with_capacity(plain.len());
    for ch in plain.chars() {
        if matches!(
            ch,
            '*' | '_' | '[' | ']' | '<' | '>' | '\\' | '`' | '~' | '|' | '&' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Escapes the characters that an HTML parser would read as a tag or an entity.
pub(super) fn escape_html(plain: &str) -> String {
    plain
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Returns `true` if `text` starts with one of the tags that begin an HTML block in CommonMark,
/// where Markdown is not parsed.
pub(super) fn starts_html_block(text: &str) -> bool {
    const BLOCK_TAGS: &str = " address article aside base basefont blockquote body caption center \
        col colgroup dd details dialog dir div dl dt fieldset figcaption figure footer form frame \
        frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem \
        nav noframes ol optgroup option p param pre script search section style summary table \
        tbody td textarea tfoot th thead title tr track ul ";

    let Some(tag) = text.trim_start().strip_prefix('<') else {
        return false;
    };
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let name_len = tag.bytes().take_while(u8::is_ascii_alphanumeric).count();
    let (name, rest) = tag.split_at(name_len);
    let ends_name = matches!(
        rest.bytes().next(),
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
    );
    ends_name
        && BLOCK_TAGS
            .split_ascii_whitespace()
            .any(|block_tag| block_tag.eq_ignore_ascii_case(name))
}

/// Returns `true` if appending `math` to `out` would form Markdown from a character that is
/// harmless elsewhere: a list, heading, or setext underline at the start of a line, or a link
/// target straight after a closing bracket.
pub(super) fn starts_markdown_construct(out: &str, math: &str) -> bool {
    match math.chars().next() {
        Some('+' | '-' | '#' | '=') => {
            let line_prefix = out.trim_end_matches([' ', '\t']);
            line_prefix.is_empty() || line_prefix.ends_with('\n')
        }
        Some('(') => out.ends_with(']'),
        _ => false,
    }
}
