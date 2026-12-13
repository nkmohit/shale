//! Shared history-conversion helpers used by every provider serializer.

use base64::Engine as _;
use serde_json::{Map, Value, json};
use shale_core::mcp::{ToolApprovalState, ToolCallRecord};
use shale_core::provider::ModelParams;
use shale_core::tree::{Attachment, AttachmentKind, Message, Role};

/// Prefix of provider call ids synthesized by Shale (never echoed to providers
/// that mint their own ids).
pub const SYNTHETIC_CALL_PREFIX: &str = "shale_call_";

/// Maximum decoded size of a text attachment inlined into a prompt.
const MAX_INLINE_TEXT_BYTES: usize = 512 * 1024;

/// Returns the provider call id of a record, synthesizing a stable one if absent.
pub(crate) fn call_id(record: &ToolCallRecord) -> String {
    record
        .provider_call_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{SYNTHETIC_CALL_PREFIX}{}", record.id))
}

/// Returns `(text, is_error)` for a tool call result to send back to the model.
pub(crate) fn tool_result(record: &ToolCallRecord) -> (String, bool) {
    if let Some(out) = &record.output {
        return (out.content.clone(), out.is_error);
    }
    match &record.approval {
        ToolApprovalState::Denied { reason } if !reason.trim().is_empty() => {
            (format!("Tool call was denied by the user: {reason}"), true)
        }
        ToolApprovalState::Denied { .. } => ("Tool call was denied by the user.".into(), true),
        _ => ("Tool call was not executed.".into(), true),
    }
}

/// Tool-call arguments as a JSON object (non-objects are wrapped/replaced).
pub(crate) fn args_object(args: &Value) -> Value {
    match args {
        Value::Object(_) => args.clone(),
        Value::Null => json!({}),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => v,
            _ => json!({}),
        },
        other => json!({ "value": other }),
    }
}

/// Ensures a tool input schema is a JSON-schema object with `type: object`.
pub(crate) fn object_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut map = map.clone();
            if !map.contains_key("type") {
                map.insert("type".into(), Value::String("object".into()));
            }
            if map.get("type").and_then(Value::as_str) == Some("object")
                && !map.contains_key("properties")
            {
                map.insert("properties".into(), Value::Object(Map::new()));
            }
            Value::Object(map)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

/// An inline image extracted from an attachment.
pub(crate) struct InlineImage<'a> {
    pub mime_type: &'a str,
    pub data_base64: &'a str,
}

/// Returns inline image data for image attachments carrying base64 data.
pub(crate) fn inline_image(att: &Attachment) -> Option<InlineImage<'_>> {
    if att.kind != AttachmentKind::Image {
        return None;
    }
    let data = att.data_base64.as_deref()?.trim();
    if data.is_empty() {
        return None;
    }
    let mime = if att.mime_type.is_empty() {
        "image/png"
    } else {
        att.mime_type.as_str()
    };
    Some(InlineImage {
        mime_type: mime,
        data_base64: data,
    })
}

/// Returns inlined text for file / snippet attachments carrying UTF-8 base64 data.
pub(crate) fn attachment_text(att: &Attachment) -> Option<String> {
    if att.kind == AttachmentKind::Image {
        return None;
    }
    let data = att.data_base64.as_deref()?.trim();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()
        .filter(|b| b.len() <= MAX_INLINE_TEXT_BYTES)?;
    let text = String::from_utf8(bytes).ok()?;
    Some(format!("[Attachment: {}]\n{}", att.name, text))
}

/// Combined system prompt: `params.system_prompt` followed by any system-role messages.
pub(crate) fn system_text(params: &ModelParams, messages: &[Message]) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(sp) = params.system_prompt.as_deref()
        && !sp.trim().is_empty()
    {
        parts.push(sp);
    }
    for m in messages {
        if m.role == Role::System && !m.content.trim().is_empty() {
            parts.push(&m.content);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// Whether an assistant message should be replayed (has content or tool calls).
pub(crate) fn assistant_has_payload(m: &Message) -> bool {
    !m.content.trim().is_empty() || !m.tool_calls.is_empty()
}

/// Normalizes a model id by stripping a vendor prefix (`openai/gpt-4o` → `gpt-4o`) and lowercasing.
pub(crate) fn bare_model(id: &str) -> String {
    let lower = id.trim().to_ascii_lowercase();
    lower.rsplit('/').next().unwrap_or(&lower).to_owned()
}
