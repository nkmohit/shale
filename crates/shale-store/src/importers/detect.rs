//! Bounded prefix format sniffer for universal chat history imports.

use serde::Deserialize;
use serde_json::Value;

use crate::error::{StoreError, StoreResult};
use crate::export::EXPORT_FORMAT;
use crate::library::refuse_library_file;

use super::chatbox::{SESSION_KEY_PREFIX, SESSION_LIST_KEY, is_v1_export};
use super::common::{strip_utf8_bom, trim_leading_ws};
use super::markdown::{parse_markdown_turn_header, update_fence_state};
use super::types::{FORMAT_SNIFF_PREFIX_BYTES, ImportSourceFormat};

/// Pure heuristic format sniffer over UTF-8 JSON, Markdown, and JSONL exports.
///
/// Inspects at most [`FORMAT_SNIFF_PREFIX_BYTES`] bytes so large exports can be
/// classified without allocating or parsing the entire archive.
pub fn detect_import_format(bytes: &[u8]) -> StoreResult<ImportSourceFormat> {
    let bytes = strip_utf8_bom(bytes);
    let trimmed = trim_leading_ws(bytes);
    if trimmed.is_empty() {
        return Err(StoreError::Import("import input is empty".to_owned()));
    }

    refuse_library_file(trimmed)?;

    let prefix_len = trimmed.len().min(FORMAT_SNIFF_PREFIX_BYTES);
    let prefix_bytes = &trimmed[..prefix_len];
    let prefix = decode_utf8_prefix(prefix_bytes, prefix_len < trimmed.len())?;

    match trimmed.first().copied() {
        Some(b'{') => detect_object_or_jsonl(prefix, trimmed.len() <= FORMAT_SNIFF_PREFIX_BYTES),
        Some(b'[') => detect_array(prefix, trimmed.len() <= FORMAT_SNIFF_PREFIX_BYTES),
        Some(_) => detect_markdown(prefix),
        None => Err(StoreError::Import("import input is empty".to_owned())),
    }
}

fn decode_utf8_prefix(slice: &[u8], truncated_at_limit: bool) -> StoreResult<&str> {
    match std::str::from_utf8(slice) {
        Ok(s) => Ok(s),
        Err(err) => {
            if truncated_at_limit && err.error_len().is_none() {
                // Prefix cut through the middle of a trailing multi-byte UTF-8 sequence.
                let valid = &slice[..err.valid_up_to()];
                std::str::from_utf8(valid)
                    .map_err(|e| StoreError::Import(format!("input is not valid UTF-8: {e}")))
            } else {
                Err(StoreError::Import(format!(
                    "input is not valid UTF-8 at byte {}",
                    err.valid_up_to()
                )))
            }
        }
    }
}

fn detect_object_or_jsonl(prefix: &str, is_complete: bool) -> StoreResult<ImportSourceFormat> {
    // Check for multi-line JSONL first: line 1 is a JSON object and either
    // another line parses as a JSON object or line 1 itself is a JSONL record
    // followed by another `{...` line.
    let mut non_empty_lines = prefix.lines().map(str::trim).filter(|l| !l.is_empty());
    if let Some(first_line) = non_empty_lines.next()
        && let Ok(Value::Object(first_obj)) = serde_json::from_str::<Value>(first_line)
    {
        let rest: Vec<&str> = non_empty_lines.take(32).collect();
        if !rest.is_empty() {
            let has_other_json_object = rest
                .iter()
                .any(|line| matches!(serde_json::from_str::<Value>(line), Ok(Value::Object(_))));
            if has_other_json_object {
                return Ok(ImportSourceFormat::Jsonl);
            }
            let first_is_jsonl_record = matches!(
                classify_single_object(&first_obj),
                Ok(ImportSourceFormat::Jsonl)
            );
            if rest.iter().any(|line| line.starts_with('{'))
                && (!is_complete || first_is_jsonl_record)
            {
                return Ok(ImportSourceFormat::Jsonl);
            }
            return Err(StoreError::Import(
                "invalid trailing content after JSON object".to_owned(),
            ));
        }
        // Single-line complete JSON object: classify by keys.
        return classify_single_object(&first_obj);
    }

    if is_complete {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(prefix) {
            return classify_single_object(&obj);
        }
        return Err(StoreError::Import(
            "malformed or truncated JSON object".to_owned(),
        ));
    }

    // Large pretty-printed JSON object exceeding the prefix window: scan top-level keys.
    let keys = scan_object_top_level_keys(prefix);
    classify_top_level_key_hints(&keys, prefix)
}

fn classify_single_object(obj: &serde_json::Map<String, Value>) -> StoreResult<ImportSourceFormat> {
    if obj.get("format").and_then(Value::as_str) == Some(EXPORT_FORMAT)
        && obj.contains_key("conversation")
        && obj.contains_key("messages")
    {
        return Ok(ImportSourceFormat::ShaleJson);
    }

    if obj.contains_key("chat-sessions")
        || obj.contains_key("chatSessions")
        || is_v1_export(obj.keys().map(String::as_str))
    {
        return Ok(ImportSourceFormat::Chatbox);
    }

    if obj.contains_key("indexedDB") || obj.contains_key("indexeddb") {
        return Ok(ImportSourceFormat::CherryStudio);
    }

    if obj.contains_key("chat_messages") {
        return Ok(ImportSourceFormat::Claude);
    }

    if obj.get("mapping").and_then(Value::as_object).is_some() {
        return Ok(ImportSourceFormat::ChatGpt);
    }

    if let Some(chat) = obj.get("chat").and_then(Value::as_object)
        && (chat.contains_key("history") || chat.contains_key("messages"))
    {
        return Ok(ImportSourceFormat::OpenWebUi);
    }

    if let Some(history) = obj.get("history").and_then(Value::as_object)
        && history.get("messages").and_then(Value::as_object).is_some()
    {
        return Ok(ImportSourceFormat::OpenWebUi);
    }

    if obj.get("topics").and_then(Value::as_array).is_some() {
        return Ok(ImportSourceFormat::CherryStudio);
    }

    if let Some(convs) = obj.get("conversations").and_then(Value::as_array) {
        if let Some(first) = convs.first().and_then(Value::as_object) {
            if first.contains_key("mapping") {
                return Ok(ImportSourceFormat::ChatGpt);
            }
            if first.contains_key("chat_messages") {
                return Ok(ImportSourceFormat::Claude);
            }
            if first.get("chat").and_then(Value::as_object).is_some() {
                return Ok(ImportSourceFormat::OpenWebUi);
            }
        }
        return Ok(ImportSourceFormat::CherryStudio);
    }

    if obj.contains_key("role") && obj.contains_key("content") {
        return Ok(ImportSourceFormat::Jsonl);
    }

    if let Some(messages) = obj.get("messages").and_then(Value::as_array)
        && (messages.is_empty()
            || messages.iter().any(|m| {
                m.as_object()
                    .is_some_and(|mo| mo.contains_key("role") && mo.contains_key("content"))
            }))
    {
        return Ok(ImportSourceFormat::Jsonl);
    }

    Err(StoreError::Import(
        "unrecognized JSON export schema".to_owned(),
    ))
}

fn detect_array(prefix: &str, is_complete: bool) -> StoreResult<ImportSourceFormat> {
    if is_complete {
        let parsed: Value = serde_json::from_str(prefix)
            .map_err(|e| StoreError::Import(format!("malformed or truncated JSON array: {e}")))?;
        let arr = parsed
            .as_array()
            .ok_or_else(|| StoreError::Import("expected JSON array".to_owned()))?;
        if arr.is_empty() {
            return Err(StoreError::Import(
                "cannot auto-detect format of an empty JSON array".to_owned(),
            ));
        }
        for item in arr {
            if let Some(obj) = item.as_object()
                && let Ok(fmt) = classify_array_element(obj)
            {
                return Ok(fmt);
            }
        }
        return Err(StoreError::Import(
            "unrecognized JSON array export schema".to_owned(),
        ));
    }

    // Large array exceeding the prefix cap: parse the first element if it fits.
    let rest = prefix.trim_start();
    let after_bracket = rest.strip_prefix('[').unwrap_or(rest).trim_start();
    if after_bracket.starts_with('{') {
        let mut de = serde_json::Deserializer::from_str(after_bracket);
        if let Ok(Value::Object(obj)) = Value::deserialize(&mut de)
            && let Ok(fmt) = classify_array_element(&obj)
        {
            return Ok(fmt);
        }
        // Even the first element exceeded 256 KiB: scan its top-level keys.
        let keys = scan_object_top_level_keys(after_bracket);
        return classify_top_level_key_hints(&keys, after_bracket);
    }

    Err(StoreError::Import(
        "unrecognized JSON array export schema".to_owned(),
    ))
}

fn classify_array_element(obj: &serde_json::Map<String, Value>) -> StoreResult<ImportSourceFormat> {
    if obj.get("format").and_then(Value::as_str) == Some(EXPORT_FORMAT)
        && obj.contains_key("conversation")
    {
        return Ok(ImportSourceFormat::ShaleJson);
    }
    if obj.contains_key("chat_messages") {
        return Ok(ImportSourceFormat::Claude);
    }
    if obj.get("mapping").and_then(Value::as_object).is_some()
        || (obj.contains_key("current_node") && obj.contains_key("create_time"))
    {
        return Ok(ImportSourceFormat::ChatGpt);
    }
    if let Some(chat) = obj.get("chat").and_then(Value::as_object)
        && (chat.contains_key("history") || chat.contains_key("messages"))
    {
        return Ok(ImportSourceFormat::OpenWebUi);
    }
    if obj.contains_key("chat-sessions") || obj.contains_key("chatSessions") {
        return Ok(ImportSourceFormat::Chatbox);
    }
    if obj.contains_key("indexedDB") || obj.contains_key("indexeddb") {
        return Ok(ImportSourceFormat::CherryStudio);
    }
    Err(StoreError::Import(
        "unrecognized JSON array element schema".to_owned(),
    ))
}

fn classify_top_level_key_hints(keys: &[String], prefix: &str) -> StoreResult<ImportSourceFormat> {
    let has = |needle: &str| keys.iter().any(|k| k == needle);
    if has("format") && prefix.contains(EXPORT_FORMAT) {
        return Ok(ImportSourceFormat::ShaleJson);
    }
    // `__exported_items` is part of the Chatbox V1 envelope. It covers exports whose
    // sessions only start after the inspected prefix.
    if has("chat-sessions")
        || has("chatSessions")
        || has(SESSION_LIST_KEY)
        || has("__exported_items")
        || keys.iter().any(|key| key.starts_with(SESSION_KEY_PREFIX))
    {
        return Ok(ImportSourceFormat::Chatbox);
    }
    if has("indexedDB") || has("indexeddb") {
        return Ok(ImportSourceFormat::CherryStudio);
    }
    if has("chat_messages") {
        return Ok(ImportSourceFormat::Claude);
    }
    if has("mapping") {
        return Ok(ImportSourceFormat::ChatGpt);
    }
    if has("chat") {
        return Ok(ImportSourceFormat::OpenWebUi);
    }
    if has("topics") || has("conversations") {
        return Ok(ImportSourceFormat::CherryStudio);
    }
    if has("role") && has("content") {
        return Ok(ImportSourceFormat::Jsonl);
    }
    if has("messages") {
        return Ok(ImportSourceFormat::Jsonl);
    }
    Err(StoreError::Import(
        "unable to detect JSON export format from prefix".to_owned(),
    ))
}

/// Scans top-level keys of a JSON object in a possibly truncated UTF-8 prefix.
fn scan_object_top_level_keys(prefix: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let bytes = prefix.as_bytes();
    let mut i = 0usize;
    let mut depth: usize = 0;

    while i < bytes.len() && keys.len() < 32 {
        let b = bytes[i];
        if b == b'"' {
            let start = i + 1;
            i += 1;
            let mut escaped = false;
            while i < bytes.len() {
                let c = bytes[i];
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    break;
                }
                i += 1;
            }
            if i < bytes.len() && depth == 1 {
                let key_slice = &prefix[start..i];
                let mut look = i + 1;
                while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                if look < bytes.len() && bytes[look] == b':' {
                    keys.push(key_slice.to_owned());
                }
            }
            i += 1;
            continue;
        }
        match b {
            b'{' | b'[' => depth = depth.saturating_add(1),
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && !keys.is_empty() {
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    keys
}

fn detect_markdown(prefix: &str) -> StoreResult<ImportSourceFormat> {
    let mut active_fence: Option<(char, usize)> = None;
    for line in prefix.lines() {
        if update_fence_state(line, &mut active_fence) {
            continue;
        }
        if active_fence.is_some() {
            continue;
        }
        if parse_markdown_turn_header(line).is_some() {
            return Ok(ImportSourceFormat::Markdown);
        }
    }
    Err(StoreError::Import(
        "unable to detect import format (expected supported JSON, JSONL, or Markdown transcript)"
            .to_owned(),
    ))
}
