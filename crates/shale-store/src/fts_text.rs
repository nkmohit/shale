//! Text preparation for the conversation search index (`messages_fts`).
//!
//! FTS5's `unicode61` tokenizer only breaks at separators, so a sentence in a
//! script written without spaces between words (Chinese, Japanese, Thai, …)
//! becomes one long token, together with any Latin word written right next to
//! it. No query for a word inside the sentence can then match.
//!
//! [`separate_unspaced_scripts`] puts a space around every character of those
//! scripts, which makes each one its own token. The same function is applied to
//! indexed content (through the [`FTS_TEXT_SQL_FUNCTION`] SQL function called by
//! the `messages_fts` triggers) and to quoted query phrases, so searching `编程`
//! becomes the phrase `"编 程"`: an exact match on two adjacent characters at any
//! position. Unlike a `trigram` index this also serves one and two character
//! queries, which is the length of most Chinese and Japanese words.

use std::borrow::Cow;

use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;

/// Name of the SQL function used by the `messages_fts` and `conversations_fts` triggers and migrations.
const FTS_TEXT_SQL_FUNCTION: &str = "shale_fts_text";
/// Name of the SQL function that extracts searchable text from `messages.tool_calls_json`.
const FTS_TOOL_TEXT_SQL_FUNCTION: &str = "shale_fts_tool_text";
/// Name of the SQL function that extracts searchable names and decoded plain text from `messages.attachments_json`.
const FTS_ATTACHMENT_TEXT_SQL_FUNCTION: &str = "shale_fts_attachment_text";
/// Name of the SQL predicate checking whether attachment metadata denotes a textual attachment.
const FTS_IS_TEXTUAL_ATTACHMENT_SQL_FUNCTION: &str = "shale_fts_is_textual_attachment";
/// Name of the SQL function that formats one attachment entry (name + clean text) from inline or blob data.
const FTS_ATTACHMENT_ENTRY_SQL_FUNCTION: &str = "shale_fts_attachment_entry";
/// Name of the SQL aggregate that joins non-empty fragments up to `MAX_FTS_FIELD_BYTES`.
const FTS_JOIN_BOUNDED_SQL_FUNCTION: &str = "shale_fts_join_bounded";

/// Maximum UTF-8 bytes extracted per message for `tool_text` or `attachment_text`.
const MAX_FTS_FIELD_BYTES: usize = 256 * 1024;
/// Maximum UTF-8 bytes decoded from a single textual attachment's `data_base64`.
const MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES: usize = 128 * 1024;
/// Maximum base64 bytes passed to the decoder for a single textual attachment.
const MAX_INDEXABLE_ATTACHMENT_BASE64_BYTES: usize = (MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES / 3) * 4;
/// Maximum recursion depth when flattening JSON tool arguments or structured outputs.
const MAX_JSON_FLATTEN_DEPTH: usize = 32;
/// Minimum length before an unbroken base64-alphabet string in JSON is treated as a blob.
const MIN_BASE64_BLOB_BYTES: usize = 128;

/// Setting that marks a pending re-index of rows written before schema version 9.
///
/// Holds the exclusive upper bound of the `messages.seq` values still to convert,
/// and is absent once nothing is left. Schema version 9 writes it.
pub(crate) const REINDEX_BEFORE_SETTING_KEY: &str = "search.unspaced_reindex_before";

/// Returns `true` for characters of scripts whose words are not delimited by
/// spaces, plus Hangul, where particles are attached to the word they follow.
///
/// Changing this set changes how text is indexed, so it needs a migration that
/// re-indexes `messages_fts`. It is separate from the knowledge base's `is_cjk`
/// for that reason: that set defines the stored lexical chunk vectors.
pub(crate) fn is_unspaced_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0E00..=0x0EFF        // Thai, Lao
            | 0x1000..=0x109F  // Myanmar
            | 0x1100..=0x11FF  // Hangul Jamo
            | 0x1780..=0x17FF  // Khmer
            | 0x3005..=0x3007  // Ideographic iteration mark, closing mark, zero
            | 0x3040..=0x30FF  // Hiragana, Katakana
            | 0x3100..=0x318F  // Bopomofo, Hangul Compatibility Jamo
            | 0x31A0..=0x31BF  // Bopomofo Extended
            | 0x31F0..=0x31FF  // Katakana Phonetic Extensions
            | 0x3400..=0x4DBF  // CJK Extension A
            | 0x4E00..=0x9FFF  // CJK Unified Ideographs
            | 0xA960..=0xA97F  // Hangul Jamo Extended-A
            | 0xAC00..=0xD7FF  // Hangul Syllables, Jamo Extended-B
            | 0xF900..=0xFAFF  // CJK Compatibility Ideographs
            | 0xFF66..=0xFFDC  // Halfwidth Katakana and Hangul
            | 0x1AFF0..=0x1B16F // Kana Extended and Supplement
            | 0x20000..=0x3FFFF // CJK Extensions B and later
    )
}

/// Inserts a space on each side of every [`is_unspaced_script`] character that
/// is not already next to whitespace. Other text is returned unchanged.
pub(crate) fn separate_unspaced_scripts(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || !text.chars().any(is_unspaced_script) {
        return Cow::Borrowed(text);
    }
    // One extra byte per (usually three byte) character.
    let mut out = String::with_capacity(text.len() + text.len() / 3 + 1);
    let mut prev: Option<char> = None;
    for c in text.chars() {
        if let Some(p) = prev
            && !p.is_whitespace()
            && !c.is_whitespace()
            && (is_unspaced_script(p) || is_unspaced_script(c))
        {
            out.push(' ');
        }
        out.push(c);
        prev = Some(c);
    }
    Cow::Owned(out)
}

/// Extracts searchable text from `messages.tool_calls_json`.
///
/// Includes `server_id`, `tool_name`, flattened `arguments`, `output.content`, and
/// flattened `output.structured_content`. Explicitly skips `provider_state`,
/// `output.parts` image base64 payloads, `data_base64` fields, inline
/// `data:...;base64,...` URIs, and long raw base64 blobs. Corrupt JSON yields `""`.
pub(crate) fn extract_tool_calls_fts_text(raw_json: &str) -> String {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return String::new();
    }
    let Ok(serde_json::Value::Array(calls)) = serde_json::from_str::<serde_json::Value>(trimmed)
    else {
        return String::new();
    };
    let mut out = String::new();
    for call in &calls {
        if out.len() >= MAX_FTS_FIELD_BYTES {
            break;
        }
        let Some(obj) = call.as_object() else {
            continue;
        };
        if let Some(server_id) = obj.get("server_id").and_then(serde_json::Value::as_str) {
            push_bounded_fragment(&mut out, server_id, MAX_FTS_FIELD_BYTES);
        }
        if let Some(tool_name) = obj.get("tool_name").and_then(serde_json::Value::as_str) {
            push_bounded_fragment(&mut out, tool_name, MAX_FTS_FIELD_BYTES);
        }
        if let Some(args) = obj.get("arguments") {
            flatten_json_values(&mut out, args, 0, MAX_FTS_FIELD_BYTES);
        }
        if let Some(output) = obj.get("output").and_then(serde_json::Value::as_object) {
            if let Some(content) = output.get("content").and_then(serde_json::Value::as_str) {
                let cleaned = strip_inline_data_urls(content);
                push_bounded_fragment(&mut out, &cleaned, MAX_FTS_FIELD_BYTES);
            }
            if let Some(structured) = output.get("structured_content") {
                flatten_json_values(&mut out, structured, 0, MAX_FTS_FIELD_BYTES);
            }
        }
    }
    out
}

/// Extracts searchable attachment names and decoded plain text from `messages.attachments_json`.
///
/// Uses [`shale_core::Attachment::redacted_name`] so URL path secrets are never indexed,
/// omits `path`, and never indexes raw `data_base64`. Only attachments classified as textual
/// by [`shale_core::tokens::is_textual_attachment`] have their base64 payload decoded and
/// validated as clean UTF-8 text (bounded by [`MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES`]).
/// Corrupt JSON yields `""`.
fn attachment_from_metadata(
    name: &str,
    mime_type: &str,
    kind_raw: Option<&str>,
    path: Option<String>,
) -> shale_core::Attachment {
    let kind = match kind_raw {
        Some("image") => shale_core::AttachmentKind::Image,
        Some("text_snippet") => shale_core::AttachmentKind::TextSnippet,
        _ => shale_core::AttachmentKind::File,
    };
    shale_core::Attachment {
        id: shale_core::AttachmentId::from_uuid(uuid::Uuid::nil()),
        name: name.to_owned(),
        mime_type: mime_type.to_owned(),
        kind,
        size_bytes: 0,
        path,
        data_base64: None,
        blob_sha256: None,
    }
}

fn extract_single_attachment_fts_text(
    name: &str,
    mime_type: &str,
    kind_raw: Option<&str>,
    path: Option<String>,
    data_base64: Option<&str>,
    blob_bytes: Option<&[u8]>,
    blob_truncated: bool,
) -> String {
    let attachment = attachment_from_metadata(name, mime_type, kind_raw, path);
    let mut out = String::new();
    let redacted = attachment.redacted_name();
    if !redacted.is_empty() {
        push_bounded_fragment(&mut out, &redacted, MAX_FTS_FIELD_BYTES);
    }
    if shale_core::tokens::is_textual_attachment(&attachment) {
        let decoded = if let Some(raw_b64) = data_base64 {
            decode_clean_attachment_text(raw_b64)
        } else if let Some(bytes) = blob_bytes {
            decode_clean_attachment_bytes(bytes, blob_truncated)
        } else {
            None
        };
        if let Some(decoded) = decoded {
            push_bounded_fragment(&mut out, &decoded, MAX_FTS_FIELD_BYTES);
        }
    }
    out
}

struct BlobPrefix {
    bytes: Vec<u8>,
    truncated: bool,
}

pub(crate) fn extract_attachments_fts_text(raw_json: &str) -> String {
    extract_attachments_fts_text_with_lookup(raw_json, |_| None)
}

pub(crate) fn extract_attachments_fts_text_conn(conn: &Connection, raw_json: &str) -> String {
    extract_attachments_fts_text_with_lookup(raw_json, |sha256| {
        if !crate::attachments::is_valid_sha256_hex(sha256) {
            return None;
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT substr(bytes, 1, ?2), size FROM attachment_blobs WHERE sha256 = ?1",
            )
            .ok()?;
        let row: Option<(Vec<u8>, i64)> = rusqlite::OptionalExtension::optional(stmt.query_row(
            rusqlite::params![sha256, MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))
        .ok()
        .flatten();
        row.map(|(bytes, size)| BlobPrefix {
            bytes,
            truncated: size > MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES as i64,
        })
    })
}

fn extract_attachments_fts_text_with_lookup(
    raw_json: &str,
    lookup_blob: impl Fn(&str) -> Option<BlobPrefix>,
) -> String {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return String::new();
    }
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(trimmed)
    else {
        return String::new();
    };
    let mut out = String::new();
    for item in &items {
        if out.len() >= MAX_FTS_FIELD_BYTES {
            break;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let mime_type = obj
            .get("mime_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let path = obj
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let kind = obj.get("kind").and_then(serde_json::Value::as_str);
        let data_base64 = obj.get("data_base64").and_then(serde_json::Value::as_str);
        let loaded_blob = if data_base64.is_none()
            && let Some(sha256) = obj.get("blob_sha256").and_then(serde_json::Value::as_str)
            && shale_core::tokens::is_textual_attachment(&attachment_from_metadata(
                name, mime_type, kind, None,
            )) {
            lookup_blob(sha256)
        } else {
            None
        };
        let (blob_bytes, blob_truncated) = match loaded_blob.as_ref() {
            Some(prefix) => (Some(prefix.bytes.as_slice()), prefix.truncated),
            None => (None, false),
        };
        let entry = extract_single_attachment_fts_text(
            name,
            mime_type,
            kind,
            path,
            data_base64,
            blob_bytes,
            blob_truncated,
        );
        if !entry.is_empty() {
            push_bounded_fragment(&mut out, &entry, MAX_FTS_FIELD_BYTES);
        }
    }
    out
}

fn decode_clean_attachment_text(raw_b64: &str) -> Option<String> {
    let trimmed = raw_b64.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated = trimmed.len() > MAX_INDEXABLE_ATTACHMENT_BASE64_BYTES;
    let slice = if truncated {
        let end =
            MAX_INDEXABLE_ATTACHMENT_BASE64_BYTES - (MAX_INDEXABLE_ATTACHMENT_BASE64_BYTES % 4);
        trimmed.get(..end)?
    } else {
        trimmed
    };
    let bytes = shale_core::mention::decode_base64(slice)?;
    decode_clean_attachment_bytes(&bytes, truncated)
}

fn decode_clean_attachment_bytes(raw: &[u8], truncated: bool) -> Option<String> {
    let limit = raw.len().min(MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES);
    let was_truncated = truncated || raw.len() > MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES;
    let slice = &raw[..limit];
    if slice.is_empty() || slice.contains(&0) {
        return None;
    }
    let text = match std::str::from_utf8(slice) {
        Ok(text) => text.to_owned(),
        Err(err) if was_truncated && err.error_len().is_none() => {
            std::str::from_utf8(&slice[..err.valid_up_to()])
                .ok()?
                .to_owned()
        }
        Err(_) => return None,
    };
    let total_chars = text.chars().count();
    if total_chars == 0 {
        return None;
    }
    let control_chars = text
        .chars()
        .filter(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        .count();
    if control_chars * 20 > total_chars {
        return None;
    }
    Some(text)
}

fn flatten_json_values(
    out: &mut String,
    value: &serde_json::Value,
    depth: usize,
    max_bytes: usize,
) {
    if depth >= MAX_JSON_FLATTEN_DEPTH || out.len() >= max_bytes {
        return;
    }
    match value {
        serde_json::Value::Null => {}
        serde_json::Value::Bool(b) => {
            push_bounded_fragment(out, if *b { "true" } else { "false" }, max_bytes)
        }
        serde_json::Value::Number(n) => push_bounded_fragment(out, &n.to_string(), max_bytes),
        serde_json::Value::String(s) => {
            let cleaned = strip_inline_data_urls(s);
            if !is_likely_base64_blob(&cleaned) {
                push_bounded_fragment(out, &cleaned, max_bytes);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                if out.len() >= max_bytes {
                    break;
                }
                flatten_json_values(out, item, depth + 1, max_bytes);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                if out.len() >= max_bytes {
                    break;
                }
                if key == "data_base64" || key == "provider_state" {
                    continue;
                }
                flatten_json_values(out, val, depth + 1, max_bytes);
            }
        }
    }
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn is_likely_base64_blob(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < MIN_BASE64_BLOB_BYTES {
        return false;
    }
    let mut has_upper = false;
    let mut has_lower = false;
    let mut has_digit = false;
    let mut has_std_sym = false;
    let mut has_url_sym = false;
    let mut has_newline = false;
    let mut non_ws_len = 0usize;
    for b in trimmed.bytes() {
        if b.is_ascii_uppercase() {
            has_upper = true;
            non_ws_len += 1;
        } else if b.is_ascii_lowercase() {
            has_lower = true;
            non_ws_len += 1;
        } else if b.is_ascii_digit() {
            has_digit = true;
            non_ws_len += 1;
        } else if matches!(b, b'+' | b'/') {
            has_std_sym = true;
            non_ws_len += 1;
        } else if matches!(b, b'-' | b'_') {
            has_url_sym = true;
            non_ws_len += 1;
        } else if b == b'=' {
            non_ws_len += 1;
        } else if matches!(b, b'\n' | b'\r') {
            has_newline = true;
        } else {
            return false;
        }
    }
    if non_ws_len < MIN_BASE64_BLOB_BYTES {
        return false;
    }
    let has_mixed = has_upper && has_lower && has_digit;
    if has_newline {
        // Multi-line wrapped base64 uses long unbroken lines (typically 64 or 76 chars)
        // rather than a short identifier per line.
        let mut lines = trimmed.lines().filter(|l| !l.is_empty()).peekable();
        while let Some(line) = lines.next() {
            if lines.peek().is_some() && line.len() < 40 {
                return false;
            }
        }
        return has_mixed || has_std_sym || trimmed.ends_with('=');
    }
    has_mixed || trimmed.ends_with('=') || (!has_url_sym && non_ws_len >= 256)
}

fn strip_inline_data_urls(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    if find_ascii_ci(bytes, b"data:").is_none() || find_ascii_ci(bytes, b";base64,").is_none() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = find_ascii_ci(rest.as_bytes(), b"data:") {
        out.push_str(&rest[..start]);
        let after_scheme = &rest[start + "data:".len()..];
        let header_limit = after_scheme.len().min(128);
        let header_region = &after_scheme[..after_scheme.floor_char_boundary(header_limit)];
        if let Some(marker) = find_ascii_ci(header_region.as_bytes(), b";base64,")
            && !header_region[..marker]
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b == b'"' || b == b'\'')
        {
            let payload_start = marker + ";base64,".len();
            let payload = &after_scheme[payload_start..];
            let payload_len = payload
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
                })
                .count();
            if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.push(' ');
            }
            rest = &payload[payload_len..];
        } else {
            out.push_str(&rest[start..start + "data:".len()]);
            rest = after_scheme;
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn push_bounded_fragment(out: &mut String, fragment: &str, max_bytes: usize) {
    let trimmed = fragment.trim();
    if trimmed.is_empty() || out.len() >= max_bytes {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    let remaining = max_bytes.saturating_sub(out.len());
    if remaining == 0 {
        return;
    }
    if trimmed.len() <= remaining {
        out.push_str(trimmed);
        return;
    }
    if remaining < 64 {
        let end = trimmed.floor_char_boundary(remaining);
        out.push_str(&trimmed[..end]);
        return;
    }
    // Keep both head and tail so stack traces / error codes at the end stay searchable.
    let head_budget = remaining / 2;
    let tail_budget = remaining - head_budget - 1;
    let head_end = trimmed.floor_char_boundary(head_budget);
    let tail_start = trimmed.ceil_char_boundary(trimmed.len().saturating_sub(tail_budget));
    out.push_str(&trimmed[..head_end]);
    out.push(' ');
    out.push_str(&trimmed[tail_start..]);
}

/// Registers the SQL functions that the `messages_fts` and `conversations_fts` triggers call.
///
/// Every connection that migrates the schema or writes to `messages` or `conversations` needs them.
pub(crate) fn register_sql_function(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function(FTS_TEXT_SQL_FUNCTION, 1, flags, |ctx| {
        // Lossy, so one damaged row can neither fail a migration nor a write.
        let text = String::from_utf8_lossy(ctx.get_raw(0).as_bytes()?);
        Ok(separate_unspaced_scripts(&text).into_owned())
    })?;
    conn.create_scalar_function(FTS_TOOL_TEXT_SQL_FUNCTION, 1, flags, |ctx| {
        let Ok(bytes) = ctx.get_raw(0).as_bytes() else {
            return Ok(String::new());
        };
        let text = String::from_utf8_lossy(bytes);
        Ok(extract_tool_calls_fts_text(&text))
    })?;
    conn.create_scalar_function(FTS_ATTACHMENT_TEXT_SQL_FUNCTION, 1, flags, |ctx| {
        let Ok(bytes) = ctx.get_raw(0).as_bytes() else {
            return Ok(String::new());
        };
        let text = String::from_utf8_lossy(bytes);
        Ok(extract_attachments_fts_text(&text))
    })?;
    conn.create_scalar_function(FTS_IS_TEXTUAL_ATTACHMENT_SQL_FUNCTION, 3, flags, |ctx| {
        let name = opt_lossy_text(ctx, 0).unwrap_or_default();
        let mime_type = opt_lossy_text(ctx, 1).unwrap_or_default();
        let kind = opt_lossy_text(ctx, 2);
        let attachment = attachment_from_metadata(&name, &mime_type, kind.as_deref(), None);
        Ok(i64::from(shale_core::tokens::is_textual_attachment(
            &attachment,
        )))
    })?;
    conn.create_scalar_function(FTS_ATTACHMENT_ENTRY_SQL_FUNCTION, 7, flags, |ctx| {
        let name = opt_lossy_text(ctx, 0).unwrap_or_default();
        let mime_type = opt_lossy_text(ctx, 1).unwrap_or_default();
        let kind = opt_lossy_text(ctx, 2);
        let path = opt_lossy_text(ctx, 3);
        let data_base64 = opt_lossy_text(ctx, 4);
        let blob_bytes = match ctx.get_raw(5) {
            rusqlite::types::ValueRef::Blob(bytes) => Some(bytes),
            _ => None,
        };
        let blob_truncated = match ctx.get_raw(6) {
            rusqlite::types::ValueRef::Integer(size) => {
                size > MAX_INDEXABLE_ATTACHMENT_TEXT_BYTES as i64
            }
            _ => false,
        };
        Ok(extract_single_attachment_fts_text(
            &name,
            &mime_type,
            kind.as_deref(),
            path,
            data_base64.as_deref(),
            blob_bytes,
            blob_truncated,
        ))
    })?;
    conn.create_aggregate_function(
        FTS_JOIN_BOUNDED_SQL_FUNCTION,
        1,
        flags,
        BoundedJoinAggregate,
    )
}

fn opt_lossy_text(ctx: &rusqlite::functions::Context<'_>, idx: usize) -> Option<String> {
    match ctx.get_raw(idx) {
        rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        _ => None,
    }
}

struct BoundedJoinAggregate;

impl rusqlite::functions::Aggregate<String, String> for BoundedJoinAggregate {
    fn init(&self, _ctx: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<String> {
        Ok(String::new())
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut String,
    ) -> rusqlite::Result<()> {
        if acc.len() >= MAX_FTS_FIELD_BYTES {
            return Ok(());
        }
        if let Some(fragment) = opt_lossy_text(ctx, 0) {
            push_bounded_fragment(acc, &fragment, MAX_FTS_FIELD_BYTES);
        }
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut rusqlite::functions::Context<'_>,
        acc: Option<String>,
    ) -> rusqlite::Result<String> {
        Ok(acc.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        extract_attachments_fts_text, extract_tool_calls_fts_text, separate_unspaced_scripts,
        strip_inline_data_urls,
    };
    use std::borrow::Cow;

    #[test]
    fn separates_only_unspaced_scripts() {
        for unchanged in ["", "plain ASCII, a-b", "Füße naïve Привет مرحبا 🚀"] {
            assert!(matches!(
                separate_unspaced_scripts(unchanged),
                Cow::Borrowed(text) if text == unchanged
            ));
        }
        assert_eq!(
            separate_unspaced_scripts("我用Rust编程 ok"),
            "我 用 Rust 编 程 ok"
        );
        assert_eq!(separate_unspaced_scripts("ひカ한𠀀"), "ひ カ 한 𠀀");
    }

    #[test]
    fn separation_is_idempotent() {
        let once = separate_unspaced_scripts("日本語, the文章\nภาษาไทย").into_owned();
        assert_eq!(separate_unspaced_scripts(&once), once);
    }

    #[test]
    fn extracts_tool_text_without_images_or_provider_state() {
        let json = serde_json::json!([{
            "server_id": "fs",
            "tool_name": "read_file",
            "arguments": {
                "path": "src/main.rs",
                "data_base64": "SHOULD_NOT_APPEAR_ARG_B64",
                "blob": format!("{}=", "Ab12".repeat(40))
            },
            "provider_state": { "signature": "OPAQUE_SIG_SECRET" },
            "output": {
                "content": "Error: ECONNREFUSED data:image/png;base64,iVBORw0KGgoAAAANSUhEUg== tail",
                "is_error": true,
                "structured_content": { "code": "ECONNREFUSED", "port": 5432 },
                "parts": [{
                    "type": "image",
                    "mime_type": "image/png",
                    "width": 1,
                    "height": 1,
                    "size_bytes": 1,
                    "data_base64": "TOOL_OUTPUT_IMAGE_BASE64_SECRET"
                }]
            }
        }])
        .to_string();
        let extracted = extract_tool_calls_fts_text(&json);
        for expected in [
            "fs",
            "read_file",
            "src/main.rs",
            "ECONNREFUSED",
            "5432",
            "tail",
        ] {
            assert!(
                extracted.contains(expected),
                "missing {expected} in {extracted}"
            );
        }
        for forbidden in [
            "SHOULD_NOT_APPEAR_ARG_B64",
            "OPAQUE_SIG_SECRET",
            "iVBORw0KGgo",
            "TOOL_OUTPUT_IMAGE_BASE64_SECRET",
        ] {
            assert!(
                !extracted.contains(forbidden),
                "leaked {forbidden} in {extracted}"
            );
        }
        assert_eq!(extract_tool_calls_fts_text("corrupt json"), "");
        assert_eq!(extract_tool_calls_fts_text("[]"), "");
    }

    #[test]
    fn extracts_attachment_names_and_clean_text_without_binary_base64() {
        let b64_text = shale_core::mention::encode_base64(b"quarterly budget projections");
        let b64_pdf = shale_core::mention::encode_base64(b"%PDF-1.4 SECRET_PDF_BYTES");
        let json = serde_json::json!([
            {
                "name": "diagram.png",
                "mime_type": "image/png",
                "kind": "image",
                "path": "/private/local/path/secret.png",
                "data_base64": "RAW_IMAGE_BASE64_NEEDLE"
            },
            {
                "name": "report.pdf",
                "mime_type": "application/pdf",
                "kind": "file",
                "data_base64": b64_pdf
            },
            {
                "name": "notes.txt",
                "mime_type": "text/plain",
                "kind": "text_snippet",
                "data_base64": b64_text
            },
            {
                "name": "example.com/private-token/page",
                "mime_type": "text/html",
                "kind": "file",
                "path": "https://example.com/private-token/page"
            }
        ])
        .to_string();
        let extracted = extract_attachments_fts_text(&json);
        for expected in [
            "diagram.png",
            "report.pdf",
            "notes.txt",
            "quarterly budget projections",
            "example.com/…",
        ] {
            assert!(
                extracted.contains(expected),
                "missing {expected} in {extracted}"
            );
        }
        for forbidden in [
            "RAW_IMAGE_BASE64_NEEDLE",
            "SECRET_PDF_BYTES",
            "private-token",
            "/private/local/path",
            &b64_text,
            &b64_pdf,
        ] {
            assert!(
                !extracted.contains(forbidden),
                "leaked {forbidden} in {extracted}"
            );
        }
        assert_eq!(extract_attachments_fts_text("unreadable"), "");
    }

    #[test]
    fn strip_inline_data_urls_leaves_plain_text_borrowed() {
        let plain = "no data uri here";
        assert!(matches!(strip_inline_data_urls(plain), Cow::Borrowed(_)));
    }

    #[test]
    fn base64_blob_filter_covers_urlsafe_and_wrapped_payloads() {
        let url_safe = format!("{}ab-_", "Ab12-_cd".repeat(18));
        let wrapped = format!(
            "{}\n{}\n{}=",
            "Ab12+/cd".repeat(9),
            "Ef34+/gh".repeat(9),
            "Ij56"
        );
        let long_slug = "alpha-beta-gamma-delta-epsilon-zeta-eta-theta-".repeat(7);
        let short_lines = (0..20)
            .map(|i| format!("TokenItem{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let json = serde_json::json!([{
            "server_id": "srv",
            "tool_name": "inspect",
            "arguments": {
                "url_safe": url_safe,
                "wrapped": wrapped,
                "long_slug": long_slug,
                "short_lines": short_lines,
            }
        }])
        .to_string();
        let extracted = extract_tool_calls_fts_text(&json);
        assert!(!extracted.contains("Ab12-_cd"));
        assert!(!extracted.contains("Ef34+/gh"));
        assert!(extracted.contains("alpha-beta-gamma"));
        assert!(extracted.contains("TokenItem0"));
        assert!(extracted.contains("TokenItem19"));
    }

    #[test]
    fn strip_inline_data_urls_is_case_insensitive_with_extended_header() {
        let upper = "prefix DATA:IMAGE/PNG;BASE64,iVBORw0KGgoAAAANSUhEUg== suffix";
        assert_eq!(strip_inline_data_urls(upper), "prefix  suffix");

        let long_mime = "start data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;charset=utf-8;base64,UEsDBBQABg== end";
        assert_eq!(strip_inline_data_urls(long_mime), "start  end");

        let non_base64 = "keep DATA:text/plain,hello and later ;base64,";
        assert_eq!(strip_inline_data_urls(non_base64), non_base64);
    }
}
