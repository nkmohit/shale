//! Turns the messages of a chat into the request format, including replayed reasoning.

use serde_json::{Value, json};
use shale_core::PDF_MIME_TYPE;
use shale_core::provider::ProviderKind;
use shale_core::tree::{Message, Role};

use crate::convert::{
    ToolImages, assistant_has_payload, assistant_replay_rounds, attachment_text, call_id,
    has_origin, inline_image, inline_pdf, message_matches_provider_model, system_text,
    tool_image_label, tool_message_as_user, tool_message_is_empty, tool_replay_state,
};
use crate::error::ProviderError;
use crate::traits::ChatRequest;

/// Assistant-message fields that OpenAI-compatible servers use for reasoning.
///
/// The names are shared by the wire format and by `provider_state`, so each
/// field is sent back under exactly the name the server streamed it with.
pub(super) const REASONING_FIELDS: [&str; 3] =
    ["reasoning_content", "reasoning", "reasoning_details"];

/// Sent to DeepSeek as `reasoning_content` when a message has none of its own.
///
/// The guide does not say what to send for replies of other models. Reports say
/// that V4 Pro rejects an empty string but accepts a space, which LiteLLM sends
/// too: <https://github.com/NousResearch/hermes-agent/pull/18263>.
pub(super) const NO_REASONING_PLACEHOLDER: &str = " ";

/// Which assistant messages carry captured reasoning in a request.
///
/// `origin` is the target's [`LlmProvider::reasoning_origin`]. Only reasoning
/// written by the same origin and model is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReasoningReplay<'a> {
    /// None: the server rejected the fields.
    Off,
    /// Only messages with tool calls.
    ToolRounds { origin: &'a str },
    /// Every message, with [`NO_REASONING_PLACEHOLDER`] where there is nothing to
    /// send. DeepSeek answers 400 to a request with `tools` unless all earlier
    /// turns have `reasoning_content`:
    /// <https://api-docs.deepseek.com/guides/thinking_mode>.
    EveryAssistantMessage { origin: &'a str },
}

impl ReasoningReplay<'_> {
    /// Whether the target wrote `msg` with `model`. The provider kind and model
    /// name are not enough, because many servers share one kind and serve the same
    /// models. The full id counts: a gateway can offer one model from several vendors.
    fn may_send(self, msg: &Message, model: &str) -> bool {
        match self {
            Self::Off => false,
            Self::ToolRounds { origin } | Self::EveryAssistantMessage { origin } => {
                has_origin(msg, origin) && msg.model_id.as_deref() == Some(model)
            }
        }
    }

    /// Fills in `reasoning_content` if the target needs it on every message.
    fn fill_missing(self, assistant: &mut Value) {
        if matches!(self, Self::EveryAssistantMessage { .. })
            && assistant
                .get("reasoning_content")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            assistant["reasoning_content"] = json!(NO_REASONING_PLACEHOLDER);
        }
    }
}

/// Returns the reasoning that belongs to the text after the last tool round of
/// `msg`, or to the whole message if it has no tool calls.
///
/// [`Message::reasoning`] joins the reasoning of all rounds without a separator,
/// so the parts already replayed on tool rounds are removed from its start. A
/// round without captured reasoning removes nothing. Returns `None` if the
/// captured parts do not match, because the rest cannot be attributed then.
fn final_answer_reasoning<'a>(
    req: &ChatRequest,
    msg: &'a Message,
    provider: ProviderKind,
) -> Option<&'a str> {
    if !message_matches_provider_model(msg, provider, &req.model) {
        return None;
    }
    let mut rest = msg.reasoning.as_deref().unwrap_or_default();
    for tc in &msg.tool_calls {
        let captured = tool_replay_state(&req.replay_state, msg, tc, provider, &req.model)
            .and_then(|state| state.get("reasoning_content"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        rest = rest.strip_prefix(captured)?;
    }
    Some(rest)
}

/// Returns `true` when `error_message` (lowercase) says that a reasoning field
/// is absent. Sending less reasoning cannot fix such a request.
fn asks_for_reasoning(error_message: &str) -> bool {
    let plain = error_message
        .replace(['`', '"', '\''], "")
        .replace(": ", ":");
    plain.contains("must be passed back")
        || reports_missing_reasoning_field(error_message)
        || REASONING_FIELDS.iter().any(|field| {
            [
                format!("{field} is missing"),
                format!("{field} is required"),
                format!("missing {field}"),
                format!("missing field {field}"),
            ]
            .iter()
            .any(|phrase| plain.contains(phrase))
        })
}

/// Returns `true` when a FastAPI validation error in `error_message` (lowercase)
/// has type `missing` and its own `loc` ends in a reasoning field.
///
/// One reply can list several errors, so a `missing` entry for another field says
/// nothing about reasoning. The text is searched instead of parsed because long
/// bodies are cut off.
fn reports_missing_reasoning_field(error_message: &str) -> bool {
    let compact: String = error_message
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '"')
        .collect();
    let is_reasoning_loc = |loc: &str| {
        loc.split_once(']')
            .and_then(|(path, _)| path.rsplit(',').next())
            .is_some_and(|field| REASONING_FIELDS.contains(&field))
    };
    compact.match_indices("type:missing").any(|(start, entry)| {
        let after = &compact[start + entry.len()..];
        if let Some(loc) = after.strip_prefix(",loc:[") {
            return is_reasoning_loc(loc);
        }
        // Keys in alphabetical order put `loc` first. A brace in between means
        // that the `loc` belongs to another entry.
        after.starts_with([',', '}'])
            && compact[..start]
                .rsplit_once("loc:[")
                .is_some_and(|(_, loc)| !loc.contains(['{', '}']) && is_reasoning_loc(loc))
    })
}

/// Explains a rejection caused by earlier replies without usable reasoning, or
/// returns `None` if `error_message` (lowercase) is about something else.
pub(super) fn missing_history_reasoning_help(
    error_message: &str,
    body: &Value,
) -> Option<&'static str> {
    let names_field = error_message.contains("reasoning_content")
        || error_message.contains("reasoning_details")
        || error_message.contains("must be passed back");
    let has_earlier_reply = body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| messages.iter().any(|m| m["role"] == "assistant"));
    (names_field && has_earlier_reply && asks_for_reasoning(error_message)).then_some(
        "This model needs its own reasoning for every earlier reply, and some replies in this \
         chat have none that it accepts. This can happen after a switch from another model or \
         provider, or in a chat from an older version of Shale. To continue, turn off MCP tools, \
         compact the branch, start a new chat, or go back to the model you used before.",
    )
}

/// Returns `true` when `error_message` (lowercase) names a reasoning field that
/// `body` replays on one of its messages, unless it asks for more reasoning.
pub(super) fn rejects_replayed_reasoning(error_message: &str, body: &Value) -> bool {
    let sent = |field: &str| {
        body.get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| messages.iter().any(|m| m.get(field).is_some()))
    };
    if asks_for_reasoning(error_message) {
        return false;
    }
    // Compare whole identifiers so `reasoning` does not match `reasoning_effort`.
    error_message
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|word| REASONING_FIELDS.contains(&word) && sent(word))
}

pub(super) fn serialize_messages(
    req: &ChatRequest,
    provider: ProviderKind,
    reasoning_replay: ReasoningReplay<'_>,
    tool_images: &ToolImages,
) -> Result<Vec<Value>, ProviderError> {
    let mut out = Vec::new();
    if let Some(sys) = system_text(&req.params, &req.messages) {
        out.push(json!({ "role": "system", "content": sys }));
    }

    // Whether the last entry of `out` is a user message that holds tool-row text.
    let mut last_is_tool_text = false;
    for msg in &req.messages {
        match msg.role {
            Role::System => {}
            Role::Tool if tool_message_is_empty(msg) => {}
            Role::Tool => {
                let tool_text =
                    serialize_user_message(&tool_message_as_user(msg), provider, &req.model)?;
                push_or_merge_user_message(&mut out, tool_text);
                last_is_tool_text = true;
            }
            Role::User => {
                let user = serialize_user_message(msg, provider, &req.model)?;
                if last_is_tool_text {
                    push_or_merge_user_message(&mut out, user);
                } else {
                    out.push(user);
                }
                last_is_tool_text = false;
            }
            Role::Assistant => {
                if !assistant_has_payload(msg) {
                    continue;
                }
                last_is_tool_text = false;
                for round in assistant_replay_rounds(msg) {
                    if round.tool_calls.is_empty() {
                        if !round.text.trim().is_empty() {
                            let mut assistant = json!({
                                "role": "assistant",
                                "content": round.text,
                            });
                            if matches!(
                                reasoning_replay,
                                ReasoningReplay::EveryAssistantMessage { .. }
                            ) && reasoning_replay.may_send(msg, &req.model)
                                && let Some(reasoning) = final_answer_reasoning(req, msg, provider)
                            {
                                assistant["reasoning_content"] = json!(reasoning);
                            }
                            reasoning_replay.fill_missing(&mut assistant);
                            out.push(assistant);
                        }
                    } else {
                        let calls: Vec<Value> = round
                            .tool_calls
                            .iter()
                            .map(|tc| {
                                let wire_name =
                                    req.tool_names.wire_name(&tc.server_id, &tc.tool_name);
                                let args_str = match &tc.arguments {
                                    Value::String(s) => s.clone(),
                                    other => serde_json::to_string(other)
                                        .unwrap_or_else(|_| "{}".to_owned()),
                                };
                                json!({
                                    "id": call_id(tc),
                                    "type": "function",
                                    "function": {
                                        "name": wire_name,
                                        "arguments": args_str,
                                    }
                                })
                            })
                            .collect();
                        let content_val = if round.text.is_empty() {
                            Value::Null
                        } else {
                            Value::String(round.text.to_owned())
                        };
                        let mut assistant = json!({
                            "role": "assistant",
                            "content": content_val,
                            "tool_calls": calls,
                        });
                        // Reasoning belongs to the round, so it is stored on only
                        // one of the round's calls (see `drain_into`).
                        if reasoning_replay.may_send(msg, &req.model)
                            && let Some(state) = round.tool_calls.iter().find_map(|tc| {
                                tool_replay_state(&req.replay_state, msg, tc, provider, &req.model)
                            })
                        {
                            for field in REASONING_FIELDS {
                                if let Some(value) = state.get(field) {
                                    assistant[field] = value.clone();
                                }
                            }
                        }
                        reasoning_replay.fill_missing(&mut assistant);
                        out.push(assistant);
                        // Chat Completions takes only text in `tool` messages, and every
                        // call must be answered before any other message. Images follow
                        // the whole round in one user message.
                        let mut image_parts = Vec::new();
                        for tc in round.tool_calls {
                            let result = tool_images.result(tc);
                            out.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id(tc),
                                "content": result.text,
                            }));
                            if !result.images.is_empty() {
                                let wire_name =
                                    req.tool_names.wire_name(&tc.server_id, &tc.tool_name);
                                image_parts.push(json!({
                                    "type": "text",
                                    "text": tool_image_label(&wire_name, result.images.len()),
                                }));
                                image_parts.extend(
                                    result
                                        .images
                                        .iter()
                                        .map(|img| image_part(img.mime_type, &img.data_base64)),
                                );
                            }
                        }
                        if !image_parts.is_empty() {
                            out.push(json!({ "role": "user", "content": image_parts }));
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn image_part(mime_type: &str, data_base64: &str) -> Value {
    json!({
        "type": "image_url",
        "image_url": {
            "url": format!("data:{mime_type};base64,{data_base64}"),
        }
    })
}

/// Appends `message` (a serialized user message), folding it into a directly
/// preceding user message.
///
/// Tool rows are sent as user text, which would put two user messages in a row.
/// Chat templates on Ollama, LM Studio and other compatible servers can reject
/// histories whose user and assistant roles do not alternate.
pub(super) fn push_or_merge_user_message(out: &mut Vec<Value>, mut message: Value) {
    fn into_parts(content: Value) -> Vec<Value> {
        match content {
            Value::Array(parts) => parts,
            Value::String(text) if text.is_empty() => Vec::new(),
            text => vec![json!({ "type": "text", "text": text })],
        }
    }

    let Some(previous) = out.last_mut().filter(|m| m["role"] == "user") else {
        out.push(message);
        return;
    };
    let merged = match (previous["content"].take(), message["content"].take()) {
        // Keep plain strings where possible: text-only servers reject content parts.
        (Value::String(first), Value::String(second)) => {
            if first.is_empty() || second.is_empty() {
                Value::String(first + &second)
            } else {
                Value::String(format!("{first}\n\n{second}"))
            }
        }
        (first, second) => {
            let mut parts = into_parts(first);
            parts.extend(into_parts(second));
            Value::Array(parts)
        }
    };
    previous["content"] = merged;
}

fn file_part(filename: &str, data_base64: &str) -> Value {
    json!({
        "type": "file",
        "file": {
            "filename": filename,
            "file_data": format!("data:{PDF_MIME_TYPE};base64,{data_base64}"),
        }
    })
}

fn serialize_user_message(
    msg: &Message,
    provider: ProviderKind,
    model: &str,
) -> Result<Value, ProviderError> {
    let mut files = Vec::new();
    let mut images = Vec::new();
    let native_pdf = shale_core::supports_native_pdf(provider, model, None);
    let base_url = provider.default_base_url();
    for att in &msg.attachments {
        if native_pdf && let Some(pdf) = inline_pdf(att, provider, base_url)? {
            files.push(pdf);
        } else if let Some(img) = inline_image(att, provider)? {
            images.push(img);
        }
    }
    let mut text = msg.content.clone();
    for att in &msg.attachments {
        if let Some(inlined) = attachment_text(att) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&inlined);
        }
    }
    if files.is_empty() && images.is_empty() {
        return Ok(json!({ "role": "user", "content": text }));
    }
    let mut parts = Vec::with_capacity(files.len() + images.len() + 1);
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    for pdf in files {
        parts.push(file_part(&pdf.filename, pdf.data_base64));
    }
    for img in images {
        parts.push(image_part(img.mime_type, img.data_base64));
    }
    Ok(json!({ "role": "user", "content": parts }))
}
