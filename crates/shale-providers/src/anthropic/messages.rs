//! Turns the messages of a chat into the request format.

use serde_json::{Value, json};
use shale_core::mcp::ToolCallRecord;
use shale_core::provider::ProviderKind;
use shale_core::tree::{Message, Role};

use crate::catalog::anthropic_supports_thinking;
use crate::convert::{
    ToolImageRules, ToolImages, args_object, assistant_has_payload, assistant_replay_rounds,
    attachment_text, call_id, has_origin, image_limits, inline_image, inline_pdf,
    message_matches_provider_model, tool_message_as_user, tool_message_is_empty, tool_replay_state,
};
use crate::error::ProviderError;
use crate::traits::ChatRequest;

use super::options::RequestOptions;

/// Rules for tool images on the server at `base_url`.
///
/// Anthropic rejects a `tool_result` that has `is_error: true` and non-text content.
fn tool_image_rules(base_url: &str) -> ToolImageRules {
    let kind = ProviderKind::Anthropic;
    ToolImageRules {
        limits: image_limits(kind),
        max_request_bytes: shale_core::request_limits(kind, base_url, None).max_body_bytes,
        allow_in_errors: false,
    }
}

/// Searches Claude may run for one user message. Each one is billed by Anthropic.
///
/// Anthropic counts `max_uses` over the whole turn, including searches made
/// before a client tool result, but only sees the earlier ones because
/// [`serialize_messages`] sends their blocks back. The value must stay the same
/// on every request of the turn: lowering it would count searches twice, and
/// changing `tools` invalidates earlier thinking blocks.
pub(super) const MAX_NATIVE_WEB_SEARCHES: u32 = 5;

/// Replay-state key holding the ordered content blocks of a tool round.
pub(super) const CONTENT_BLOCKS_KEY: &str = "content_blocks";

/// Returns whether `block` belongs to a server-side web search.
pub(super) fn is_web_search_block(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("server_tool_use" | "web_search_tool_result")
    )
}

/// Returns whether an earlier round of this turn already used native search.
pub(super) fn replays_web_search(req: &ChatRequest) -> bool {
    req.replay_state
        .values()
        .filter_map(|state| state.get(CONTENT_BLOCKS_KEY)?.as_array())
        .flatten()
        .any(is_web_search_block)
}

/// Whether `block` brings text into the model's context that Anthropic fetched.
///
/// This covers the results of every server tool, not only of web search. A search can
/// also fail or find nothing. No text from outside reached the model then.
pub(super) fn holds_fetched_text(block: &Value) -> bool {
    let type_of = |value: &Value, suffix: &str| {
        value
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|name| name.ends_with(suffix))
    };
    type_of(block, "_tool_result")
        && match block.get("content") {
            Some(Value::Array(results)) => !results.is_empty(),
            Some(Value::String(text)) => !text.is_empty(),
            Some(result @ Value::Object(_)) => !type_of(result, "_error"),
            _ => false,
        }
}

/// Marks `block` as a prompt cache breakpoint with the default 5-minute lifetime.
///
/// Anthropic caches the prefix `tools` -> `system` -> `messages` up to each marked
/// block and accepts at most 4 markers per request. Shale uses three: the last
/// tool, the system prompt and the last user block. The first two keep their
/// prefixes reusable when only the later parts change. The last one moves forward
/// with the conversation, and Anthropic looks back up to 20 blocks from it for the
/// entry written by the previous request. Prompts below the model's minimum
/// cacheable length are processed uncached without an error, so no length check is
/// needed here.
///
/// Cache writes cost more than plain input, so callers mark only prefixes that a
/// later request can repeat (see [`PromptReuse`]).
pub(super) fn mark_cache_breakpoint(block: &mut Value) {
    if let Some(fields) = block.as_object_mut() {
        fields.insert("cache_control".into(), json!({ "type": "ephemeral" }));
    }
}

/// Last content block of the newest user message. User messages hold only text,
/// image, document and `tool_result` blocks, all of which accept `cache_control`
/// (`thinking` blocks, which do not, occur only in assistant messages).
pub(super) fn last_user_content_block(messages: &mut [Value]) -> Option<&mut Value> {
    messages
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?
        .get_mut("content")?
        .as_array_mut()?
        .last_mut()
}

pub(super) struct BuiltRequestBody {
    pub(super) body: Value,
    pub(super) sent_prior_turn_thinking: bool,
    pub(super) sent_any_thinking: bool,
    pub(super) sent_tool_images: bool,
}

pub(super) struct SerializedMessages {
    pub(super) messages: Vec<Value>,
    pub(super) sent_prior_turn_thinking: bool,
    pub(super) sent_any_thinking: bool,
    pub(super) sent_tool_images: bool,
}

/// Serializes one client tool call.
fn tool_use_block(req: &ChatRequest, tc: &ToolCallRecord) -> Value {
    json!({
        "type": "tool_use",
        "id": call_id(tc),
        "name": req.tool_names.wire_name(&tc.server_id, &tc.tool_name),
        "input": args_object(&tc.arguments),
    })
}

/// Serializes the results of one round's client tool calls.
fn tool_result_blocks(tool_calls: &[ToolCallRecord], tool_images: &ToolImages) -> Vec<Value> {
    tool_calls
        .iter()
        .map(|tc| {
            let result = tool_images.result(tc);
            let content = if result.images.is_empty() {
                Value::String(result.text)
            } else {
                let mut blocks = vec![json!({ "type": "text", "text": result.text })];
                blocks.extend(
                    result
                        .images
                        .iter()
                        .map(|img| image_block(img.mime_type, &img.data_base64)),
                );
                Value::Array(blocks)
            };
            json!({
                "type": "tool_result",
                "tool_use_id": call_id(tc),
                "content": content,
                "is_error": result.is_error,
            })
        })
        .collect()
}

/// Converts conversation history into Anthropic's strict alternating user/assistant messages.
///
/// Only thinking blocks written by `origin` are replayed.
pub(super) fn serialize_messages(
    req: &ChatRequest,
    opts: RequestOptions,
    origin: &str,
    base_url: &str,
) -> Result<SerializedMessages, ProviderError> {
    struct Turn {
        role: &'static str,
        blocks: Vec<Value>,
    }

    let mut turns: Vec<Turn> = Vec::new();
    let push_turn = |turns: &mut Vec<Turn>, role: &'static str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = turns.last_mut()
            && last.role == role
        {
            last.blocks.extend(blocks);
            return;
        }
        turns.push(Turn { role, blocks });
    };

    let last_user_idx = req.messages.iter().rposition(|m| m.role == Role::User);
    let model_supports_thinking = anthropic_supports_thinking(&req.model);
    let mut sent_prior_turn_thinking = false;
    let mut sent_any_thinking = false;
    let tool_images = if opts.allow_tool_images {
        ToolImages::select(req, tool_image_rules(base_url))
    } else {
        ToolImages::default()
    };

    for (msg_idx, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => {}
            Role::Tool if tool_message_is_empty(msg) => {}
            Role::Tool => {
                let blocks = build_user_blocks(&tool_message_as_user(msg), &req.model, base_url)?;
                push_turn(&mut turns, "user", blocks);
            }
            Role::User => {
                let blocks = build_user_blocks(msg, &req.model, base_url)?;
                push_turn(&mut turns, "user", blocks);
            }
            Role::Assistant => {
                // Anthropic requires the first message to have role "user"; drop
                // any leading assistant turns (and their paired tool_results)
                // that appear before the first user turn.
                if turns.is_empty() || !assistant_has_payload(msg) {
                    continue;
                }
                let is_prior_turn = last_user_idx.is_some_and(|u| msg_idx < u);
                let allow_thinking_for_msg = model_supports_thinking
                    && has_origin(msg, origin)
                    && opts.allow_thinking_blocks
                    && (!is_prior_turn || opts.allow_prior_turn_thinking);

                for round in assistant_replay_rounds(msg) {
                    let mut blocks = Vec::new();
                    // A round that ran with native web search goes back in its
                    // original block order. Without the search blocks Claude
                    // loses the results, restarts the search limit, and never
                    // runs a search deferred behind a client tool call.
                    let recorded = round
                        .tool_calls
                        .first()
                        .filter(|_| {
                            message_matches_provider_model(msg, ProviderKind::Anthropic, &req.model)
                        })
                        .and_then(|tc| req.replay_state.get(&call_id(tc)))
                        .and_then(|state| state.get(CONTENT_BLOCKS_KEY))
                        .and_then(Value::as_array);
                    if let Some(recorded) = recorded {
                        for block in recorded {
                            match block.get("type").and_then(Value::as_str) {
                                Some("thinking" | "redacted_thinking") => {
                                    if allow_thinking_for_msg {
                                        blocks.push(block.clone());
                                        sent_any_thinking = true;
                                    }
                                }
                                Some("tool_use") => {
                                    let id = block.get("id").and_then(Value::as_str);
                                    if let Some(tc) = round
                                        .tool_calls
                                        .iter()
                                        .find(|tc| Some(call_id(tc).as_str()) == id)
                                    {
                                        blocks.push(tool_use_block(req, tc));
                                    }
                                }
                                _ => blocks.push(block.clone()),
                            }
                        }
                        push_turn(&mut turns, "assistant", blocks);
                        push_turn(
                            &mut turns,
                            "user",
                            tool_result_blocks(round.tool_calls, &tool_images),
                        );
                        continue;
                    }
                    // Replay the leading thinking block(s) before any text/tool_use block so
                    // extended-thinking assistant turns always begin with thinking, while
                    // preserving interleaved thinking blocks attached to subsequent tool_use calls.
                    let first_thinking_emitted = if allow_thinking_for_msg
                        && let Some(first_tc) = round.tool_calls.first()
                        && let Some(arr) = tool_replay_state(
                            &req.replay_state,
                            msg,
                            first_tc,
                            ProviderKind::Anthropic,
                            &req.model,
                        )
                        .and_then(|s| s.get("thinking_blocks"))
                        .and_then(Value::as_array)
                        && !arr.is_empty()
                    {
                        blocks.extend(arr.iter().cloned());
                        sent_any_thinking = true;
                        if is_prior_turn {
                            sent_prior_turn_thinking = true;
                        }
                        true
                    } else {
                        false
                    };
                    if !round.text.trim().is_empty() {
                        blocks.push(json!({ "type": "text", "text": round.text }));
                    }
                    for (idx, tc) in round.tool_calls.iter().enumerate() {
                        if allow_thinking_for_msg
                            && (idx > 0 || !first_thinking_emitted)
                            && let Some(arr) = tool_replay_state(
                                &req.replay_state,
                                msg,
                                tc,
                                ProviderKind::Anthropic,
                                &req.model,
                            )
                            .and_then(|s| s.get("thinking_blocks"))
                            .and_then(Value::as_array)
                            && !arr.is_empty()
                        {
                            blocks.extend(arr.iter().cloned());
                            sent_any_thinking = true;
                            if is_prior_turn {
                                sent_prior_turn_thinking = true;
                            }
                        }
                        blocks.push(tool_use_block(req, tc));
                    }
                    if blocks.is_empty() {
                        continue;
                    }
                    push_turn(&mut turns, "assistant", blocks);

                    if !round.tool_calls.is_empty() {
                        push_turn(
                            &mut turns,
                            "user",
                            tool_result_blocks(round.tool_calls, &tool_images),
                        );
                    }
                }
            }
        }
    }

    if turns.is_empty() {
        turns.push(Turn {
            role: "user",
            blocks: vec![json!({ "type": "text", "text": EMPTY_USER_MESSAGE_PLACEHOLDER })],
        });
    }

    let messages = turns
        .into_iter()
        .map(|t| {
            // Keep tool_result blocks first within any merged user message.
            let mut blocks = t.blocks;
            if t.role == "user" {
                blocks.sort_by_key(|b| {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        0u8
                    } else {
                        1u8
                    }
                });
            }
            json!({
                "role": t.role,
                "content": blocks,
            })
        })
        .collect();

    Ok(SerializedMessages {
        messages,
        sent_prior_turn_thinking,
        sent_any_thinking,
        sent_tool_images: !tool_images.is_empty(),
    })
}

/// Non-empty marker emitted when a user message has no text or inlineable attachments,
/// since Anthropic rejects empty text blocks (`text: ""`) with HTTP 400.
const EMPTY_USER_MESSAGE_PLACEHOLDER: &str = "[empty message]";

fn image_block(mime_type: &str, data_base64: &str) -> Value {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": mime_type,
            "data": data_base64,
        }
    })
}

fn document_block(data_base64: &str) -> Value {
    json!({
        "type": "document",
        "source": {
            "type": "base64",
            "media_type": shale_core::PDF_MIME_TYPE,
            "data": data_base64,
        }
    })
}

fn build_user_blocks(
    msg: &Message,
    model: &str,
    base_url: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut blocks = Vec::new();
    let native_pdf = shale_core::supports_native_pdf(ProviderKind::Anthropic, model, None);
    for att in &msg.attachments {
        if native_pdf && let Some(pdf) = inline_pdf(att, ProviderKind::Anthropic, base_url)? {
            blocks.push(document_block(pdf.data_base64));
        } else if let Some(img) = inline_image(att, ProviderKind::Anthropic)? {
            blocks.push(image_block(img.mime_type, img.data_base64));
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
    if !text.trim().is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    } else if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": EMPTY_USER_MESSAGE_PLACEHOLDER }));
    }
    Ok(blocks)
}
