//! Conversion of `tools/call` results into [`ToolCallOutput`].

use serde_json::Value;
use shale_core::{
    MAX_TOOL_IMAGES_PER_CALL, MAX_TOOL_OUTPUT_PARTS, Message, ToolCallOutput, ToolImage,
    ToolOutputPart, decode_untrusted_base64, sniff_audio_mime,
};

/// Maximum size of `ToolCallOutput.content` stored for audit/display.
pub const MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// Default maximum bytes of a single tool output sent back to the model.
pub const DEFAULT_MODEL_TOOL_OUTPUT_PER_CALL_BYTES: usize = 32 * 1024;

/// Default maximum total bytes of tool outputs across a turn/conversation sent back to the model.
pub const DEFAULT_MODEL_TOOL_OUTPUT_TOTAL_BYTES: usize = 128 * 1024;

/// Minimum total tool-output budget when derived from a small model context window.
const MIN_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES: usize = 4 * 1024;

/// Maximum total tool-output budget when derived from a large model context window.
const MAX_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES: usize = 256 * 1024;

/// Minimum per-call tool-output budget when derived from a small model context window.
const MIN_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES: usize = 2 * 1024;

/// Maximum per-call tool-output budget when derived from a large model context window.
const MAX_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES: usize = 64 * 1024;

/// Longest resource URI kept as a typed part. Longer ones stay in the text only.
const MAX_RESOURCE_URI_BYTES: usize = 2 * 1024;

/// Longest server-declared MIME type repeated in a placeholder.
const MAX_DECLARED_MIME_CHARS: usize = 64;

/// Marker appended to truncated output.
pub const TRUNCATION_MARKER: &str = "[truncated]";

/// Prefix used when a tool output is omitted because the total model budget was exhausted.
pub const TOOL_OUTPUT_OMITTED_PREFIX: &str = "[tool output omitted: ";

/// Model-facing byte budgets for tool outputs sent back to a provider.
///
/// Full tool outputs (up to [`MAX_OUTPUT_BYTES`]) are preserved in storage and
/// UI display; this budget constrains only the copy sent to the model so many
/// parallel calls or multi-round tool loops cannot overflow the context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolOutputBudget {
    /// Maximum UTF-8 bytes allowed for any single tool call output.
    pub per_call_bytes: usize,
    /// Maximum cumulative UTF-8 bytes allowed across all tool outputs sent to the model.
    pub total_bytes: usize,
}

impl Default for ToolOutputBudget {
    fn default() -> Self {
        Self {
            per_call_bytes: DEFAULT_MODEL_TOOL_OUTPUT_PER_CALL_BYTES,
            total_bytes: DEFAULT_MODEL_TOOL_OUTPUT_TOTAL_BYTES,
        }
    }
}

impl ToolOutputBudget {
    /// Creates an explicit budget, ensuring `per_call_bytes <= total_bytes`.
    #[must_use]
    pub const fn new(per_call_bytes: usize, total_bytes: usize) -> Self {
        let per_call = if per_call_bytes > total_bytes {
            total_bytes
        } else {
            per_call_bytes
        };
        Self {
            per_call_bytes: per_call,
            total_bytes,
        }
    }

    /// Derives a model-facing tool-output budget from a model's context window
    /// (in tokens). Falls back to [`Self::default`] when unknown or zero.
    ///
    /// Reserves roughly 25% of the context window (~4 bytes/token) for cumulative
    /// tool outputs and roughly 1/12 of the context window per individual call,
    /// clamped to conservative floor and ceiling bounds.
    #[must_use]
    pub fn for_context_window(context_window_tokens: Option<u32>) -> Self {
        let Some(tokens) = context_window_tokens.filter(|&t| t > 0) else {
            return Self::default();
        };
        let window_bytes = (tokens as usize).saturating_mul(4);
        let total_bytes = (window_bytes / 4).clamp(
            MIN_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES,
            MAX_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES,
        );
        let per_call_bytes = (window_bytes / 12)
            .clamp(
                MIN_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES,
                MAX_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES,
            )
            .min(total_bytes);
        Self {
            per_call_bytes,
            total_bytes,
        }
    }
}

/// Summary of adjustments performed by [`apply_tool_output_budget`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolOutputBudgetReport {
    /// Total number of tool outputs inspected.
    pub outputs_seen: usize,
    /// Number of tool outputs truncated to fit the per-call or total budget.
    pub outputs_truncated: usize,
    /// Number of tool outputs omitted because the total budget was exhausted.
    pub outputs_omitted: usize,
    /// Total UTF-8 bytes across all tool outputs before budgeting.
    pub original_bytes: usize,
    /// Total UTF-8 bytes across all tool outputs after budgeting (excluding omission notices).
    pub kept_bytes: usize,
}

/// Truncates `text` to at most `max_bytes` bytes on a UTF-8 character
/// boundary, appending [`TRUNCATION_MARKER`] (included in the budget).
#[must_use]
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = format!("\n{TRUNCATION_MARKER}");
    let budget = max_bytes.saturating_sub(suffix.len());
    let cut = floor_char_boundary(text, budget);
    if cut == 0 {
        return TRUNCATION_MARKER.to_owned();
    }
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&text[..cut]);
    out.push_str(&suffix);
    out
}

/// Finds the largest byte index `<= max_bytes` that is a valid UTF-8 character
/// boundary in `text`.
#[must_use]
fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut cut = max_bytes.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// Truncates `text` so that `prefix + suffix` is at most `max_bytes` bytes and
/// ends on a UTF-8 character boundary. Returns `None` if `max_bytes` cannot fit
/// at least one character of `text` plus `suffix`.
#[must_use]
fn truncate_utf8_with_suffix(text: &str, max_bytes: usize, suffix: &str) -> Option<String> {
    if max_bytes <= suffix.len() {
        return None;
    }
    let payload_budget = max_bytes - suffix.len();
    let cut = floor_char_boundary(text, payload_budget);
    if cut == 0 {
        return None;
    }
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&text[..cut]);
    out.push_str(suffix);
    Some(out)
}

fn format_per_call_truncation_notice(per_call_bytes: usize, original_bytes: usize) -> String {
    format!(
        "\n[truncated: tool output exceeded per-call budget of {per_call_bytes} bytes ({original_bytes} bytes total)]"
    )
}

fn format_total_truncation_notice(total_bytes: usize, original_bytes: usize) -> String {
    format!(
        "\n[truncated: total tool output budget of {total_bytes} bytes reached ({original_bytes} bytes total)]"
    )
}

fn format_omitted_notice(total_bytes: usize, original_bytes: usize) -> String {
    format!(
        "{TOOL_OUTPUT_OMITTED_PREFIX}total tool output budget of {total_bytes} bytes exceeded ({original_bytes} bytes omitted)]"
    )
}

/// Enforces `budget` in place across all tool outputs in `messages` before
/// sending them to a model provider.
///
/// Walks messages from newest to oldest (preserving forward call order within
/// each message), capping each output to `budget.per_call_bytes` and the
/// cumulative kept bytes to `budget.total_bytes`. Prioritizing newer messages
/// ensures fresh tool rounds and subsequent user turns retain budget while
/// older turns yield space. Outputs that exceed the per-call or remaining total
/// budget are truncated on a UTF-8 character boundary with a clear annotation;
/// older or later outputs after the total budget is exhausted are replaced with
/// an omission notice, and their images are dropped with them. The number of
/// images sent is limited separately when the provider request is built.
///
/// Intended to be called on a request-local clone of conversation history so
/// stored/in-memory history remains unmodified. Never panics on any UTF-8 input
/// or budget size.
pub fn apply_tool_output_budget(
    messages: &mut [Message],
    budget: ToolOutputBudget,
) -> ToolOutputBudgetReport {
    let effective_per_call = budget.per_call_bytes.min(budget.total_bytes);
    let mut remaining = budget.total_bytes;
    let mut report = ToolOutputBudgetReport::default();

    for msg in messages.iter_mut().rev() {
        for tc in msg.tool_calls.iter_mut() {
            let Some(out) = tc.output.as_mut() else {
                continue;
            };
            report.outputs_seen += 1;
            let orig_len = out.content.len();
            report.original_bytes = report.original_bytes.saturating_add(orig_len);

            if remaining == 0 {
                out.content = format_omitted_notice(budget.total_bytes, orig_len);
                out.structured_content = None;
                out.parts.clear();
                report.outputs_omitted += 1;
                continue;
            }

            let allowed = effective_per_call.min(remaining);
            if orig_len <= allowed {
                remaining = remaining.saturating_sub(orig_len);
                report.kept_bytes = report.kept_bytes.saturating_add(orig_len);
                continue;
            }

            let hit_total = remaining < effective_per_call;
            let notice = if hit_total {
                format_total_truncation_notice(budget.total_bytes, orig_len)
            } else {
                format_per_call_truncation_notice(effective_per_call, orig_len)
            };

            if let Some(truncated) = truncate_utf8_with_suffix(&out.content, allowed, &notice) {
                let kept = truncated.len();
                remaining = remaining.saturating_sub(kept);
                report.kept_bytes = report.kept_bytes.saturating_add(kept);
                out.content = truncated;
                out.structured_content = None;
                report.outputs_truncated += 1;
            } else {
                remaining = 0;
                out.content = format_omitted_notice(budget.total_bytes, orig_len);
                out.structured_content = None;
                out.parts.clear();
                report.outputs_omitted += 1;
            }
        }
    }

    report
}

fn decoded_len(base64: &str) -> usize {
    let trimmed = base64.trim_end_matches('=');
    trimmed.len() * 3 / 4
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Server-declared MIME type, made safe to repeat inside a one-line placeholder.
fn declared_mime(value: &Value) -> String {
    let mime: String = str_field(value, "mimeType")
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '[' | ']'))
        .take(MAX_DECLARED_MIME_CHARS)
        .collect();
    if mime.is_empty() {
        "unknown".to_owned()
    } else {
        mime
    }
}

/// Collects the text and typed parts of one tool result.
#[derive(Default)]
struct ResultParts {
    lines: Vec<String>,
    parts: Vec<ToolOutputPart>,
    image_count: usize,
}

impl ResultParts {
    fn push_part(&mut self, part: ToolOutputPart) {
        if self.parts.len() < MAX_TOOL_OUTPUT_PARTS {
            self.parts.push(part);
        }
    }

    /// Keeps `image` and returns its placeholder.
    fn keep_image(&mut self, image: ToolImage) -> String {
        let placeholder = image.placeholder();
        self.image_count += 1;
        self.push_part(ToolOutputPart::Image(image));
        placeholder
    }

    fn at_image_limit(&self) -> bool {
        self.image_count >= MAX_TOOL_IMAGES_PER_CALL || self.parts.len() >= MAX_TOOL_OUTPUT_PARTS
    }

    fn add_image(&mut self, part: &Value) -> String {
        let data = str_field(part, "data").unwrap_or_default();
        let reason = if self.at_image_limit() {
            format!("limit is {MAX_TOOL_IMAGES_PER_CALL} images per tool call")
        } else {
            match ToolImage::from_base64(data) {
                Ok(image) => return self.keep_image(image),
                Err(err) => err.to_string(),
            }
        };
        format!(
            "[image: unavailable, {reason} (declared {}, {} bytes)]",
            declared_mime(part),
            decoded_len(data)
        )
    }

    fn add_audio(&mut self, part: &Value) -> String {
        let data = str_field(part, "data").unwrap_or_default();
        // The container is identified by its first bytes, so decode only those.
        let head = data.get(..data.len().min(16)).unwrap_or_default();
        let detected = decode_untrusted_base64(head).and_then(|bytes| sniff_audio_mime(&bytes));
        let size = decoded_len(data);
        let Some(mime) = detected else {
            return format!(
                "[audio: unavailable, unrecognized format (declared {}, {size} bytes)]",
                declared_mime(part)
            );
        };
        self.push_part(ToolOutputPart::Audio {
            mime_type: mime.to_owned(),
            size_bytes: size as u64,
        });
        format!("[audio: {mime}, {size} bytes]")
    }

    fn add_resource(&mut self, resource: &Value) -> String {
        if let Some(text) = str_field(resource, "text") {
            return text.to_owned();
        }
        let uri = str_field(resource, "uri").unwrap_or_default();
        let blob = str_field(resource, "blob").unwrap_or_default();
        if !self.at_image_limit()
            && let Ok(image) = ToolImage::from_base64(blob)
        {
            let placeholder = self.keep_image(image);
            return format!("[resource: {uri}]\n{placeholder}");
        }
        format!(
            "[resource: {uri} ({}, {} bytes)]",
            declared_mime(resource),
            decoded_len(blob)
        )
    }

    fn add(&mut self, part: &Value) {
        let line = match str_field(part, "type").unwrap_or_default() {
            "text" => str_field(part, "text").unwrap_or_default().to_owned(),
            "image" => self.add_image(part),
            "audio" => self.add_audio(part),
            "resource" => match part.get("resource") {
                Some(resource) => self.add_resource(resource),
                None => "[resource: missing]".to_owned(),
            },
            "resource_link" => {
                let uri = str_field(part, "uri").unwrap_or_default();
                if !uri.is_empty() && uri.len() <= MAX_RESOURCE_URI_BYTES {
                    self.push_part(ToolOutputPart::ResourceLink {
                        uri: uri.to_owned(),
                    });
                }
                format!("[resource: {uri}]")
            }
            other => format!("[unsupported content type: {other}]"),
        };
        self.lines.push(line);
    }
}

/// Maps a `tools/call` `result` object to the output shown to the model.
///
/// Text is capped at [`MAX_OUTPUT_BYTES`]. Images and audio are identified from
/// their bytes, never from the declared MIME type, and images outside the
/// `shale_core::tool_media` limits are replaced by a placeholder that says why.
/// Annotations and any other server-provided metadata are ignored.
#[must_use]
pub fn format_tool_result(result: &Value) -> ToolCallOutput {
    let mut collected = ResultParts::default();
    for part in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collected.add(part);
    }
    let structured = result
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .cloned();
    let mut content = collected.lines.join("\n");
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
        parts: collected.parts,
    }
}

/// Builds an error output for failures outside the tool itself.
#[must_use]
pub fn error_output(message: impl AsRef<str>) -> ToolCallOutput {
    ToolCallOutput {
        content: truncate_utf8(message.as_ref(), MAX_OUTPUT_BYTES),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use shale_core::{ConversationId, MessageStatus, ProviderKind, ToolCallRecord};

    fn assistant_msg_with_outputs(outputs: Vec<String>) -> Message {
        let mut msg = Message::assistant(
            ConversationId::new(),
            None,
            ProviderKind::OpenAi,
            "gpt-4o",
            "",
            MessageStatus::Complete,
        );
        for (i, text) in outputs.into_iter().enumerate() {
            let mut tc = ToolCallRecord::pending("srv", format!("tool_{i}"), json!({}));
            tc.output = Some(ToolCallOutput {
                content: text,
                is_error: false,
                structured_content: Some(json!({"idx": i})),
                parts: Vec::new(),
            });
            msg.tool_calls.push(tc);
        }
        msg
    }

    /// 1x1 transparent PNG.
    const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[test]
    fn formats_mixed_content() {
        let out = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "data": PNG_BASE64, "mimeType": "image/png"},
                {"type": "audio", "data": "UklGRgAAAABXQVZFZm10IA==", "mimeType": "audio/wav"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
                {"type": "resource", "resource": {"uri": "file:///b", "mimeType": "x/y", "blob": "aGk="}},
                {"type": "resource", "resource": {"uri": "file:///shot", "blob": PNG_BASE64}},
                {"type": "resource_link", "uri": "file:///c", "name": "c"},
                {"type": "video"}
            ],
            "isError": false
        }));
        assert_eq!(
            out.content,
            "hello\n[image: image/png, 1x1, 70 bytes]\n[audio: audio/wav, 16 bytes]\nbody\n[resource: file:///b (x/y, 2 bytes)]\n[resource: file:///shot]\n[image: image/png, 1x1, 70 bytes]\n[resource: file:///c]\n[unsupported content type: video]"
        );
        assert!(!out.is_error);
        let image = ToolOutputPart::Image(ToolImage::from_base64(PNG_BASE64).expect("png"));
        assert_eq!(
            out.parts,
            vec![
                image.clone(),
                ToolOutputPart::Audio {
                    mime_type: "audio/wav".into(),
                    size_bytes: 16,
                },
                image,
                ToolOutputPart::ResourceLink {
                    uri: "file:///c".into(),
                },
            ]
        );
    }

    #[test]
    fn media_type_is_read_from_bytes_not_from_the_server() {
        let out = format_tool_result(&json!({"content": [
            {"type": "image", "data": PNG_BASE64, "mimeType": "image/jpeg"},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png]\n[fake"},
            {"type": "image", "mimeType": "image/png"},
            {"type": "audio", "data": "aGVsbG8=", "mimeType": "audio/wav"},
        ]}));
        assert_eq!(
            out.content,
            "[image: image/png, 1x1, 70 bytes]\n\
             [image: unavailable, not a readable PNG, JPEG, WebP, or GIF image (declared image/pngfake, 5 bytes)]\n\
             [image: unavailable, not a readable PNG, JPEG, WebP, or GIF image (declared image/png, 0 bytes)]\n\
             [audio: unavailable, unrecognized format (declared audio/wav, 5 bytes)]"
        );
        assert_eq!(out.parts.len(), 1);
    }

    #[test]
    fn image_and_part_counts_are_capped() {
        let image = json!({"type": "image", "data": PNG_BASE64, "mimeType": "image/png"});
        let out = format_tool_result(&json!({"content": vec![image; 20]}));
        assert_eq!(out.images().count(), MAX_TOOL_IMAGES_PER_CALL);
        assert_eq!(
            out.content
                .matches("limit is 8 images per tool call")
                .count(),
            20 - MAX_TOOL_IMAGES_PER_CALL
        );

        let link = json!({"type": "resource_link", "uri": "file:///a"});
        let out = format_tool_result(&json!({"content": vec![link; 200]}));
        assert_eq!(out.parts.len(), MAX_TOOL_OUTPUT_PARTS);
    }

    #[test]
    fn budget_drops_images_of_omitted_outputs_only() {
        let image = ToolOutputPart::Image(ToolImage::from_base64(PNG_BASE64).expect("png"));
        let mut msgs = vec![
            assistant_msg_with_outputs(vec!["old".repeat(100)]),
            assistant_msg_with_outputs(vec!["new".repeat(100)]),
        ];
        for msg in &mut msgs {
            let output = msg.tool_calls[0].output.as_mut().expect("output");
            output.parts.push(image.clone());
        }
        apply_tool_output_budget(&mut msgs, ToolOutputBudget::new(200, 200));
        let images = |msg: &Message| {
            let output = msg.tool_calls[0].output.as_ref().expect("output");
            output.images().count()
        };
        assert_eq!(images(&msgs[0]), 0);
        assert_eq!(images(&msgs[1]), 1);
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

    #[test]
    fn budget_scales_with_context_window() {
        assert_eq!(
            ToolOutputBudget::for_context_window(None),
            ToolOutputBudget::default()
        );
        assert_eq!(
            ToolOutputBudget::for_context_window(Some(0)),
            ToolOutputBudget::default()
        );
        let small = ToolOutputBudget::for_context_window(Some(4_096));
        let medium = ToolOutputBudget::for_context_window(Some(32_768));
        let large = ToolOutputBudget::for_context_window(Some(200_000));
        let huge = ToolOutputBudget::for_context_window(Some(2_000_000));
        assert!(small.total_bytes < medium.total_bytes);
        assert!(medium.total_bytes < large.total_bytes);
        assert!(large.total_bytes <= huge.total_bytes);
        assert!(small.per_call_bytes <= small.total_bytes);
        assert_eq!(huge.total_bytes, MAX_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES);
        assert_eq!(huge.per_call_bytes, MAX_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES);
    }

    #[test]
    fn budget_enforces_per_call_and_total_across_parallel_calls() {
        // 20 parallel calls at 2 KiB each = 40 KiB raw, budgeted to 512 B/call and 2048 B total.
        let mut msgs = vec![assistant_msg_with_outputs(
            (0..20)
                .map(|i| format!("call-{i:02}:{}", "x".repeat(2048)))
                .collect(),
        )];
        let budget = ToolOutputBudget::new(512, 2048);
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 20);
        assert_eq!(report.outputs_truncated, 4);
        assert_eq!(report.outputs_omitted, 16);
        assert!(report.kept_bytes <= budget.total_bytes);

        let calls = &msgs[0].tool_calls;
        for tc in &calls[..4] {
            let out = tc.output.as_ref().expect("output present");
            assert!(out.content.len() <= budget.per_call_bytes);
            assert!(out.content.contains("[truncated:"));
            assert!(out.structured_content.is_none());
        }
        for tc in &calls[4..] {
            let out = tc.output.as_ref().expect("output present");
            assert!(out.content.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
            assert!(out.structured_content.is_none());
        }
    }

    #[test]
    fn budget_truncation_is_utf8_safe_and_prioritizes_newest_messages() {
        let emoji_payload = "🚀日本語€".repeat(200);
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![format!("old:{emoji_payload}")]),
            assistant_msg_with_outputs(vec![
                format!("new-0:{emoji_payload}"),
                format!("new-1:{emoji_payload}"),
            ]),
        ];
        let budget = ToolOutputBudget::new(300, 450);
        let report = apply_tool_output_budget(&mut msgs, budget);
        assert!(report.kept_bytes <= budget.total_bytes);
        assert_eq!(report.outputs_truncated, 2);
        assert_eq!(report.outputs_omitted, 1);

        // Newest message keeps both of its tool calls (truncated to fit budget).
        let new_0 = &msgs[1].tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content;
        let new_1 = &msgs[1].tool_calls[1]
            .output
            .as_ref()
            .expect("output")
            .content;
        assert!(new_0.starts_with("new-0:"));
        assert!(new_0.len() <= budget.per_call_bytes);
        assert!(new_0.contains("[truncated:"));
        assert!(new_1.starts_with("new-1:"));
        assert!(new_1.len() <= budget.per_call_bytes);
        assert!(new_1.contains("[truncated:"));

        // Older message yields budget and is omitted once total budget is exhausted.
        let old = &msgs[0].tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content;
        assert!(old.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
    }

    #[test]
    fn budget_prioritizes_newer_rounds_over_older_turns_preserving_call_order() {
        // Turn 1 alone exceeds total_bytes (1024 B), followed by Turn 2 with 3 parallel calls.
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![
                format!("turn1-call0:{}", "a".repeat(2048)),
                format!("turn1-call1:{}", "b".repeat(2048)),
            ]),
            assistant_msg_with_outputs(vec![
                format!("turn2-call0:{}", "c".repeat(2048)),
                format!("turn2-call1:{}", "d".repeat(2048)),
                format!("turn2-call2:{}", "e".repeat(2048)),
            ]),
        ];
        let budget = ToolOutputBudget::new(512, 1024);
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 5);
        assert_eq!(report.outputs_truncated, 2);
        assert_eq!(report.outputs_omitted, 3);
        assert!(report.kept_bytes <= budget.total_bytes);

        // Within the newest message, forward call order is preserved: call 0 and call 1 are kept,
        // call 2 is omitted once total_bytes is exhausted.
        let t2_c0 = &msgs[1].tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content;
        let t2_c1 = &msgs[1].tool_calls[1]
            .output
            .as_ref()
            .expect("output")
            .content;
        let t2_c2 = &msgs[1].tool_calls[2]
            .output
            .as_ref()
            .expect("output")
            .content;
        assert!(t2_c0.starts_with("turn2-call0:"));
        assert!(t2_c0.len() <= budget.per_call_bytes);
        assert!(t2_c1.starts_with("turn2-call1:"));
        assert!(t2_c1.len() <= budget.per_call_bytes);
        assert!(t2_c2.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));

        // All tool outputs from Turn 1 are omitted so Turn 2 is never starved.
        for tc in &msgs[0].tool_calls {
            let out = tc.output.as_ref().expect("output");
            assert!(out.content.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
            assert!(out.structured_content.is_none());
        }
    }

    #[test]
    fn budget_does_not_poison_when_real_output_starts_with_omitted_prefix() {
        let sentinel_like = format!("{TOOL_OUTPUT_OMITTED_PREFIX}literal line from output.rs]");
        let follow_up = "real subsequent tool output that must be preserved".to_owned();
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![follow_up.clone()]),
            assistant_msg_with_outputs(vec![sentinel_like.clone(), follow_up.clone()]),
        ];
        let budget = ToolOutputBudget::new(512, 2048);
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 3);
        assert_eq!(report.outputs_truncated, 0);
        assert_eq!(report.outputs_omitted, 0);
        assert_eq!(
            msgs[1].tool_calls[0]
                .output
                .as_ref()
                .expect("output")
                .content,
            sentinel_like
        );
        assert_eq!(
            msgs[1].tool_calls[1]
                .output
                .as_ref()
                .expect("output")
                .content,
            follow_up
        );
        assert_eq!(
            msgs[0].tool_calls[0]
                .output
                .as_ref()
                .expect("output")
                .content,
            follow_up
        );
    }

    #[test]
    fn tiny_and_zero_budgets_never_panic() {
        for total in [0usize, 1, 5, 32, 80, 120] {
            let mut msgs = vec![assistant_msg_with_outputs(vec![
                "🔥".repeat(100),
                "é".repeat(100),
            ])];
            let report = apply_tool_output_budget(&mut msgs, ToolOutputBudget::new(total, total));
            assert!(report.kept_bytes <= total);
            for tc in &msgs[0].tool_calls {
                let text = &tc.output.as_ref().expect("output").content;
                assert!(!text.is_empty());
            }
        }
    }
}
