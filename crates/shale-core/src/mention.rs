//! Pure `@` context mention trigger parser, span stripper, and base64 attachment helpers.
//!
//! Designed for zero-allocation-overhead composer autocomplete (`@file`, `@folder`,
//! `@knowledge`, `@url`, `@mcp`) with strict email-address rejection (`user@example.com`).

use serde::{Deserialize, Serialize};

/// Category of an inline `@` context mention in the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionCategory {
    File,
    Folder,
    Knowledge,
    Url,
    Mcp,
}

impl MentionCategory {
    /// All supported mention categories in display order.
    pub const ALL: [Self; 5] = [
        Self::File,
        Self::Folder,
        Self::Knowledge,
        Self::Url,
        Self::Mcp,
    ];

    /// Canonical lowercase trigger prefix including `@`.
    #[must_use]
    pub const fn as_prefix(self) -> &'static str {
        match self {
            Self::File => "@file",
            Self::Folder => "@folder",
            Self::Knowledge => "@knowledge",
            Self::Url => "@url",
            Self::Mcp => "@mcp",
        }
    }

    /// Lowercase keyword without `@`.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
            Self::Knowledge => "knowledge",
            Self::Url => "url",
            Self::Mcp => "mcp",
        }
    }

    /// Short human-readable description shown in the mention popover.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::File => "Attach a local or indexed file",
            Self::Folder => "Ground this turn with a local knowledge folder",
            Self::Knowledge => "Search & attach specific cited passages",
            Self::Url => "Fetch and attach clean text from a web URL",
            Self::Mcp => "Attach a resource from a connected MCP server",
        }
    }

    /// Short category badge text.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Folder => "Folder",
            Self::Knowledge => "RAG",
            Self::Url => "Web",
            Self::Mcp => "MCP",
        }
    }
}

/// Active `@` mention span detected at the composer cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionTrigger {
    /// Byte offset of the `@` character in the composer text.
    pub start_byte: usize,
    /// Byte offset of the cursor (end of the active mention span).
    pub end_byte: usize,
    /// Raw text after `@` up to `end_byte`.
    pub raw_query: String,
    /// Resolved category if the user has typed a recognized category prefix
    /// (e.g. `@file`, `@file `, `@file:`, `@folder`, `@knowledge`, `@url`).
    pub category: Option<MentionCategory>,
    /// Filter / search query inside the category (or fuzzy filter when `category` is `None`).
    pub filter: String,
}

/// Parses an active `@` context mention at `cursor_byte` in `text`.
///
/// Rules:
/// - Handles start-of-input (`"@file"`) and mid-sentence (`"Explain @file main.rs"`).
/// - Ignores email addresses and identifiers where `@` is preceded by an ASCII
///   alphanumeric or identifier character (`user@example.com`, `a.b+c@d.io`).
/// - Allows spaces inside the filter only once a recognized category prefix
///   (`@file `, `@folder `, `@knowledge `, `@url `, `@mcp `) has been entered (up to a newline).
/// - Never panics on arbitrary byte offsets or multi-byte UTF-8 input.
#[must_use]
pub fn parse_mention_trigger(text: &str, cursor_byte: usize) -> Option<MentionTrigger> {
    let end_byte = clamp_to_char_boundary(text, cursor_byte);
    let prefix = text.get(..end_byte)?;
    if prefix.is_empty() {
        return None;
    }

    // Limit scan to the current line (never cross a newline).
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let line_prefix = prefix.get(line_start..)?;

    // Scan backwards through `@` occurrences on the current line to find the
    // nearest valid mention trigger.
    for (rel_at, _) in line_prefix.rmatch_indices('@') {
        let abs_at = line_start + rel_at;
        if !is_valid_trigger_boundary(text, abs_at) {
            continue;
        }
        let after_at = text.get(abs_at + 1..end_byte)?;
        if after_at.contains(['\n', '\r']) {
            continue;
        }

        if let Some((category, filter)) = parse_category_and_filter(after_at) {
            return Some(MentionTrigger {
                start_byte: abs_at,
                end_byte,
                raw_query: after_at.to_owned(),
                category: Some(category),
                filter: filter.to_owned(),
            });
        }

        // Without a recognized category prefix, whitespace ends the token so
        // ordinary text like "@unknown something" does not stay open.
        if !after_at.chars().any(char::is_whitespace) {
            return Some(MentionTrigger {
                start_byte: abs_at,
                end_byte,
                raw_query: after_at.to_owned(),
                category: None,
                filter: after_at.to_owned(),
            });
        }
    }

    None
}

/// Strips `trigger` from `text`, collapsing any duplicate horizontal space left
/// behind at the splice point, and returns `(updated_text, new_cursor_byte)`.
#[must_use]
pub fn strip_mention_trigger(text: &str, trigger: &MentionTrigger) -> (String, usize) {
    let start = clamp_to_char_boundary(text, trigger.start_byte);
    let end = clamp_to_char_boundary(text, trigger.end_byte).max(start);

    let before = text.get(..start).unwrap_or("");
    let after = text.get(end..).unwrap_or("");

    let mut out = String::with_capacity(before.len() + after.len());
    let before_ends_space = before.ends_with(' ');
    let after_starts_space = after.starts_with(' ');

    if before_ends_space && after_starts_space {
        out.push_str(before);
        let cursor = out.len();
        out.push_str(after.get(1..).unwrap_or(""));
        return (out, cursor);
    }

    if before.is_empty() && after_starts_space {
        out.push_str(after.trim_start_matches(' '));
        return (out, 0);
    }

    out.push_str(before);
    let cursor = out.len();
    out.push_str(after);
    (out, cursor)
}

/// Encodes raw bytes as standard RFC 4648 base64 (with `=` padding).
#[must_use]
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if input.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for &[b0, b1, b2] in chunks {
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }

    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }

    out
}

/// Decodes a standard RFC 4648 base64 string into UTF-8 text (returns `None` on
/// invalid base64 or invalid UTF-8).
#[must_use]
pub fn decode_base64_utf8(raw_b64: &str) -> Option<String> {
    String::from_utf8(decode_base64(raw_b64)?).ok()
}

/// Decodes a standard padded RFC 4648 base64 string into raw bytes (returns
/// `None` on invalid base64).
#[must_use]
pub fn decode_base64(raw_b64: &str) -> Option<Vec<u8>> {
    let trimmed = raw_b64.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    if !trimmed.is_ascii() || !trimmed.len().is_multiple_of(4) {
        return None;
    }

    let decode_val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let bytes = trimmed.as_bytes();
    let num_chunks = bytes.len() / 4;
    let mut decoded = Vec::with_capacity(num_chunks * 3);

    for (idx, &[c0, c1, c2, c3]) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == num_chunks;
        let v0 = decode_val(c0)?;
        let v1 = decode_val(c1)?;
        if c2 == b'=' {
            if !is_last || c3 != b'=' {
                return None;
            }
            decoded.push((v0 << 2) | (v1 >> 4));
        } else if c3 == b'=' {
            if !is_last {
                return None;
            }
            let v2 = decode_val(c2)?;
            decoded.push((v0 << 2) | (v1 >> 4));
            decoded.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = decode_val(c2)?;
            let v3 = decode_val(c3)?;
            decoded.push((v0 << 2) | (v1 >> 4));
            decoded.push((v1 << 4) | (v2 >> 2));
            decoded.push((v2 << 6) | v3);
        }
    }

    Some(decoded)
}

fn clamp_to_char_boundary(text: &str, byte_idx: usize) -> usize {
    let mut idx = byte_idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn is_valid_trigger_boundary(text: &str, at_byte: usize) -> bool {
    if at_byte == 0 {
        return true;
    }
    let Some(prev) = text.get(..at_byte).and_then(|s| s.chars().next_back()) else {
        return true;
    };
    // Reject email addresses (`user@example.com`, `a.b+c@domain.io`) and
    // identifiers immediately preceding `@`.
    !(prev.is_alphanumeric() || matches!(prev, '_' | '.' | '+' | '-' | '%'))
}

fn parse_category_and_filter(after_at: &str) -> Option<(MentionCategory, &str)> {
    for category in MentionCategory::ALL {
        let kw = category.keyword();
        if after_at.len() < kw.len() {
            continue;
        }
        let Some((head, rest)) = after_at.split_at_checked(kw.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(kw) {
            continue;
        }
        if rest.is_empty() {
            return Some((category, ""));
        }
        if let Some(stripped) = rest.strip_prefix(':').or_else(|| rest.strip_prefix(' ')) {
            return Some((category, stripped.trim_start()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bare_and_partial_mentions() {
        let bare = parse_mention_trigger("@", 1).expect("bare @");
        assert_eq!(bare.start_byte, 0);
        assert_eq!(bare.end_byte, 1);
        assert_eq!(bare.category, None);
        assert_eq!(bare.filter, "");

        let partial = parse_mention_trigger("Explain @fi", 11).expect("mid-sentence @fi");
        assert_eq!(partial.start_byte, 8);
        assert_eq!(partial.end_byte, 11);
        assert_eq!(partial.category, None);
        assert_eq!(partial.filter, "fi");
    }

    #[test]
    fn parse_mid_sentence_categories_with_space_or_colon() {
        let file = parse_mention_trigger("Check @file src/main.rs", 23).expect("@file");
        assert_eq!(file.start_byte, 6);
        assert_eq!(file.end_byte, 23);
        assert_eq!(file.category, Some(MentionCategory::File));
        assert_eq!(file.filter, "src/main.rs");

        let file_colon = parse_mention_trigger("Check @file:Cargo.toml", 22).expect("@file:");
        assert_eq!(file_colon.category, Some(MentionCategory::File));
        assert_eq!(file_colon.filter, "Cargo.toml");

        let folder = parse_mention_trigger("Use @folder docs", 16).expect("@folder");
        assert_eq!(folder.category, Some(MentionCategory::Folder));
        assert_eq!(folder.filter, "docs");

        let knowledge =
            parse_mention_trigger("Compare @knowledge sumtree virtual layout", 41).expect("@rag");
        assert_eq!(knowledge.category, Some(MentionCategory::Knowledge));
        assert_eq!(knowledge.filter, "sumtree virtual layout");

        let url = parse_mention_trigger("Read @url https://example.com/docs", 34).expect("@url");
        assert_eq!(url.category, Some(MentionCategory::Url));
        assert_eq!(url.filter, "https://example.com/docs");

        let mcp = parse_mention_trigger("Read @mcp schema", 16).expect("@mcp");
        assert_eq!(mcp.category, Some(MentionCategory::Mcp));
        assert_eq!(mcp.filter, "schema");
    }

    #[test]
    fn ignores_email_addresses_and_identifiers() {
        assert_eq!(parse_mention_trigger("user@example.com", 16), None);
        assert_eq!(parse_mention_trigger("Contact user@example.com", 24), None);
        assert_eq!(
            parse_mention_trigger("first.last+tag@sub.domain.org", 29),
            None
        );
        assert_eq!(parse_mention_trigger("foo_bar@baz", 11), None);
        assert_eq!(parse_mention_trigger("a-b@c.com", 9), None);
    }

    #[test]
    fn allows_opening_punctuation_before_at() {
        let paren = parse_mention_trigger("See (@file main.rs", 18).expect("(@file");
        assert_eq!(paren.start_byte, 5);
        assert_eq!(paren.category, Some(MentionCategory::File));
        assert_eq!(paren.filter, "main.rs");
    }

    #[test]
    fn strip_mention_trigger_removes_span_cleanly() {
        let text = "Explain @file main.rs please";
        let trig = parse_mention_trigger(text, 21).expect("trigger");
        let (stripped, cursor) = strip_mention_trigger(text, &trig);
        assert_eq!(stripped, "Explain please");
        assert_eq!(cursor, 8);

        let start_text = "@file main.rs explain";
        let trig2 = parse_mention_trigger(start_text, 13).expect("trigger2");
        let (stripped2, cursor2) = strip_mention_trigger(start_text, &trig2);
        assert_eq!(stripped2, "explain");
        assert_eq!(cursor2, 0);

        let end_text = "Review @url https://example.com";
        let trig3 = parse_mention_trigger(end_text, end_text.len()).expect("trigger3");
        let (stripped3, cursor3) = strip_mention_trigger(end_text, &trig3);
        assert_eq!(stripped3, "Review ");
        assert_eq!(cursor3, 7);
    }

    #[test]
    fn base64_encode_decode_roundtrip() {
        for sample in [
            "",
            "a",
            "ab",
            "abc",
            "hello world\nline 2 🚀",
            "fn main() {}",
        ] {
            let encoded = encode_base64(sample.as_bytes());
            let decoded = decode_base64_utf8(&encoded).expect("valid utf-8 base64");
            assert_eq!(decoded, sample);
        }
    }
}
