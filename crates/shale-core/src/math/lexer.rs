//! Inline/display math delimiter scanner and LaTeX tokenizer.

use super::ast::{MAX_MATH_TOKENS, MathSegment, MathSpan};
use super::parse_latex;

/// Scans `text` in `O(N)` time and locates inline (`$...$`) and display (`$$...$$`, `\[...\]`)
/// math spans while skipping backtick code spans, escaped `\$`, and currency literals such as
/// `$100` or `$50 and $100`.
#[must_use]
pub fn find_math_spans(text: &str) -> Vec<MathSpan> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0usize;

    while i < n {
        // Skip inline code spans (`...` or ```...```) so `$x$` inside backticks is untouched.
        if bytes[i] == b'`' {
            let tick_start = i;
            let mut tick_len = 0usize;
            while i < n && bytes[i] == b'`' {
                tick_len += 1;
                i += 1;
            }
            if let Some(close_end) = find_closing_backticks(bytes, i, tick_len) {
                i = close_end;
            } else {
                // Unclosed backtick run; advance past just the opening run.
                i = tick_start + tick_len;
            }
            continue;
        }

        // Handle backslash escapes and `\[...\]` display math.
        if bytes[i] == b'\\' {
            if i + 1 < n
                && bytes[i + 1] == b'['
                && !is_escaped(bytes, i)
                && let Some((content_end, close_end)) = find_closing_bracket_math(bytes, i + 2)
            {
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
            // Skip escaped byte (if ASCII) or just the backslash.
            i += 1;
            if i < n && bytes[i].is_ascii() {
                i += 1;
            }
            continue;
        }

        // Handle `$$...$$` display math or `$...$` inline math.
        if bytes[i] == b'$' {
            if i + 1 < n && bytes[i + 1] == b'$' {
                if let Some((content_end, close_end)) = find_closing_double_dollar(bytes, i + 2) {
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

    spans
}

/// Splits `text` into alternating [`MathSegment::Text`], [`MathSegment::InlineMath`], and
/// [`MathSegment::DisplayMath`] segments.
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
        let raw = span.content(text).to_owned();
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

fn find_closing_double_dollar(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let n = bytes.len();
    let mut i = start;
    while i + 1 < n {
        if bytes[i] == b'$' && bytes[i + 1] == b'$' && !is_escaped(bytes, i) {
            return Some((i, i + 2));
        }
        i += 1;
    }
    None
}

fn find_closing_bracket_math(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let n = bytes.len();
    let mut i = start;
    while i + 1 < n {
        if bytes[i] == b'\\' && bytes[i + 1] == b']' && !is_escaped(bytes, i) {
            return Some((i, i + 2));
        }
        i += 1;
    }
    None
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

pub(super) fn unescape_dollar_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'$') {
            chars.next();
            out.push('$');
        } else {
            out.push(ch);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Token {
    Command(String),
    Number(String),
    Ident(String),
    Operator(String),
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Caret,
    Underscore,
    Ampersand,
    DoubleBackslash,
    RawTextArg(String),
}

pub(super) fn tokenize(input: &str) -> (Vec<Token>, bool) {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    let mut truncated = false;

    while let Some((idx, ch)) = chars.next() {
        if tokens.len() >= MAX_MATH_TOKENS {
            truncated = true;
            break;
        }

        if ch.is_whitespace() {
            continue;
        }

        match ch {
            '{' => tokens.push(Token::LBrace),
            '}' => tokens.push(Token::RBrace),
            '[' => tokens.push(Token::LBracket),
            ']' => tokens.push(Token::RBracket),
            '^' => tokens.push(Token::Caret),
            '_' => tokens.push(Token::Underscore),
            '&' => tokens.push(Token::Ampersand),
            '\\' => {
                let Some(&(_, next_ch)) = chars.peek() else {
                    tokens.push(Token::Operator("\\".to_owned()));
                    continue;
                };
                if next_ch == '\\' {
                    chars.next();
                    tokens.push(Token::DoubleBackslash);
                } else if next_ch.is_ascii_alphabetic() {
                    let cmd_start = idx + 1;
                    let mut cmd_end = cmd_start;
                    while let Some(&(c_idx, c)) = chars.peek() {
                        if c.is_ascii_alphabetic() {
                            cmd_end = c_idx + c.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let name = input.get(cmd_start..cmd_end).unwrap_or("").to_owned();
                    let is_text_cmd = matches!(
                        name.as_str(),
                        "text" | "textrm" | "textbf" | "textit" | "operatorname"
                    );
                    tokens.push(Token::Command(name));

                    // For `\text{...}` preserve spaces verbatim inside the braced argument.
                    if is_text_cmd {
                        while let Some(&(_, ws)) = chars.peek() {
                            if ws.is_whitespace() {
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if matches!(chars.peek(), Some(&(_, '{'))) {
                            chars.next(); // consume '{'
                            let mut depth = 1usize;
                            let mut buf = String::new();
                            for (_, tc) in chars.by_ref() {
                                if tc == '{' {
                                    depth += 1;
                                    buf.push(tc);
                                } else if tc == '}' {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                    buf.push(tc);
                                } else {
                                    buf.push(tc);
                                }
                            }
                            tokens.push(Token::RawTextArg(buf));
                        }
                    }
                } else {
                    // Single-character symbol command like `\,`, `\;`, `\{`, `\}`, `\$`, `\|`, `\ `.
                    chars.next();
                    tokens.push(Token::Command(next_ch.to_string()));
                }
            }
            '0'..='9' => {
                let start = idx;
                let mut end = idx + ch.len_utf8();
                let mut saw_dot = false;
                while let Some(&(c_idx, c)) = chars.peek() {
                    if c.is_ascii_digit() {
                        end = c_idx + c.len_utf8();
                        chars.next();
                    } else if c == '.' && !saw_dot {
                        saw_dot = true;
                        end = c_idx + c.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Number(
                    input.get(start..end).unwrap_or("").to_owned(),
                ));
            }
            c if is_math_operator_char(c) => {
                let rendered = if c == '-' {
                    "−".to_owned()
                } else {
                    c.to_string()
                };
                tokens.push(Token::Operator(rendered));
            }
            c => {
                tokens.push(Token::Ident(c.to_string()));
            }
        }
    }

    (tokens, truncated)
}

fn is_math_operator_char(c: char) -> bool {
    matches!(
        c,
        '+' | '-' | '=' | '<' | '>' | '*' | '/' | '!' | ',' | ';' | ':' | '(' | ')' | '|' | '\''
    )
}
