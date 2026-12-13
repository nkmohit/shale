//! Conversion of `tools/call` results into [`ToolCallOutput`].

use serde_json::Value;
use shale_core::ToolCallOutput;

/// Maximum size of `ToolCallOutput.content` handed back to the model.
pub const MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// Marker appended to truncated output.
pub const TRUNCATION_MARKER: &str = "[truncated]";

/// Truncates `text` to at most `max_bytes` bytes on a UTF-8 character
/// boundary, appending [`TRUNCATION_MARKER`] (included in the budget).
#[must_use]
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = format!("\n{TRUNCATION_MARKER}");
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut cut = budget.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    if cut == 0 {
        return TRUNCATION_MARKER.to_owned();
    }
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&text[..cut]);
    out.push_str(&suffix);
    out
}

fn decoded_len(base64: &str) -> usize {
    let trimmed = base64.trim_end_matches('=');
    trimmed.len() * 3 / 4
}

fn describe_part(part: &Value) -> String {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    let str_field = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    match kind {
        "text" => str_field(part, "text").unwrap_or_default(),
        "image" | "audio" => {
            let mime = str_field(part, "mimeType").unwrap_or_else(|| "unknown".into());
            let size = part
                .get("data")
                .and_then(Value::as_str)
                .map_or(0, decoded_len);
            format!("[{kind}: {mime}, {size} bytes]")
        }
        "resource" => match part.get("resource") {
            Some(res) => {
                if let Some(text) = str_field(res, "text") {
                    text
                } else {
                    let uri = str_field(res, "uri").unwrap_or_default();
                    let mime = str_field(res, "mimeType").unwrap_or_else(|| "unknown".into());
                    let size = res
                        .get("blob")
                        .and_then(Value::as_str)
                        .map_or(0, decoded_len);
                    format!("[resource: {uri} ({mime}, {size} bytes)]")
                }
            }
            None => "[resource: missing]".to_owned(),
        },
        "resource_link" => {
            format!("[resource: {}]", str_field(part, "uri").unwrap_or_default())
        }
        other => format!("[unsupported content type: {other}]"),
    }
}

/// Maps a `tools/call` `result` object to the output shown to the model.
///
/// Output is capped at [`MAX_OUTPUT_BYTES`]. Annotations and any other
/// server-provided metadata are ignored.
#[must_use]
pub fn format_tool_result(result: &Value) -> ToolCallOutput {
    let parts: Vec<String> = result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(describe_part).collect())
        .unwrap_or_default();
    let structured = result
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .cloned();
    let mut content = parts.join("\n");
    if content.is_empty()
        && let Some(structured) = &structured
    {
        content = structured.to_string();
    }
    let structured = structured.filter(|v| v.to_string().len() <= MAX_OUTPUT_BYTES);
    ToolCallOutput {
        content: truncate_utf8(&content, MAX_OUTPUT_BYTES),
        is_error: result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        structured_content: structured,
    }
}

/// Builds an error output for failures outside the tool itself.
#[must_use]
pub fn error_output(message: impl AsRef<str>) -> ToolCallOutput {
    ToolCallOutput {
        content: truncate_utf8(message.as_ref(), MAX_OUTPUT_BYTES),
        is_error: true,
        structured_content: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_mixed_content() {
        let out = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
                {"type": "resource", "resource": {"uri": "file:///b", "mimeType": "x/y", "blob": "aGk="}},
                {"type": "resource_link", "uri": "file:///c", "name": "c"},
                {"type": "video"}
            ],
            "isError": false
        }));
        assert_eq!(
            out.content,
            "hello\n[image: image/png, 5 bytes]\nbody\n[resource: file:///b (x/y, 2 bytes)]\n[resource: file:///c]\n[unsupported content type: video]"
        );
        assert!(!out.is_error);
    }

    #[test]
    fn is_error_and_structured_content_pass_through() {
        let out = format_tool_result(&json!({
            "content": [], "isError": true, "structuredContent": {"a": 1}
        }));
        assert!(out.is_error);
        assert_eq!(out.content, r#"{"a":1}"#);
        assert_eq!(out.structured_content, Some(json!({"a": 1})));
    }

    #[test]
    fn truncates_on_char_boundary_with_marker() {
        let text = "€".repeat(1000); // 3 bytes each
        for max in [11usize, 12, 13, 14, 15, 16, 100, 101] {
            let out = truncate_utf8(&text, max);
            assert!(out.len() <= max, "{} > {max}", out.len());
            assert!(out.ends_with(TRUNCATION_MARKER));
        }
        assert_eq!(truncate_utf8("short", 100), "short");
        // Budget smaller than the marker still yields valid output.
        assert!(truncate_utf8(&text, 3).ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn huge_results_are_capped() {
        let big = "é".repeat(MAX_OUTPUT_BYTES);
        let out = format_tool_result(&json!({"content": [{"type": "text", "text": big}]}));
        assert!(out.content.len() <= MAX_OUTPUT_BYTES);
        assert!(out.content.ends_with(TRUNCATION_MARKER));
    }
}
