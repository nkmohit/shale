//! Helpers for the lines and labels of all diagram kinds.

use super::flowchart::strip_outer_quotes;
use super::types::MAX_MERMAID_LABEL_CHARS;

// ---------------------------------------------------------------------------
// Line Preprocessing & Header Detection
// ---------------------------------------------------------------------------

pub(super) fn preprocess_lines(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_frontmatter = false;
    let mut saw_any_content = false;

    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if !saw_any_content && trimmed == "---" {
            in_frontmatter = true;
            saw_any_content = true;
            continue;
        }
        if in_frontmatter {
            if trimmed == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("%%") {
            continue;
        }
        saw_any_content = true;
        let stripped = strip_inline_comment(trimmed).trim();
        if !stripped.is_empty() {
            out.push(stripped.to_owned());
        }
    }
    out
}

fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
        } else if !in_quote && i + 1 < bytes.len() && bytes[i] == b'%' && bytes[i + 1] == b'%' {
            return line.get(..i).unwrap_or("");
        }
        i += 1;
    }
    line
}

pub(super) fn normalize_label(raw: &str) -> String {
    let unquoted = strip_outer_quotes(raw);
    let normalized = unquoted
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("<BR/>", "\n")
        .replace("<BR>", "\n");
    truncate_label(normalized.trim())
}

pub(super) fn truncate_label(s: &str) -> String {
    if s.chars().count() <= MAX_MERMAID_LABEL_CHARS {
        return s.to_owned();
    }
    s.chars().take(MAX_MERMAID_LABEL_CHARS).collect()
}

pub(super) fn skip_ws(s: &str, cursor: &mut usize) {
    let bytes = s.as_bytes();
    while *cursor < bytes.len() && bytes[*cursor].is_ascii_whitespace() {
        *cursor += 1;
    }
}

pub(super) fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut next = idx + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next
}
