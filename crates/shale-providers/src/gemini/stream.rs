//! Decoder for the chunks of a streaming reply.

use std::collections::VecDeque;

use serde::Deserialize;
use serde_json::{Value, json};
use shale_core::provider::{SecretKey, TokenUsage};

use crate::convert::{MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, next_synthetic_call_id};
use crate::error::{
    ProviderError, classify_error_payload, extract_error_reason, redact, truncate_message,
};
use crate::http::{SseDecoder, retry_info_secs};
use crate::images::{MAX_GENERATED_IMAGES_PER_TURN, image_from_base64};
use crate::sse::SseEvent;
use crate::traits::{FinishReason, StreamPart, finish_reason_for_turn};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiStreamChunk {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    #[serde(default)]
    usage_metadata: Option<GeminiUsageMetadata>,
    #[serde(default)]
    prompt_feedback: Option<GeminiPromptFeedback>,
    #[serde(default)]
    error: Option<Value>,
}

impl GeminiStreamChunk {
    /// Whether this chunk carries model output or billed output tokens.
    fn has_output(&self) -> bool {
        let billed = self.usage_metadata.as_ref().is_some_and(|usage| {
            usage.candidates_token_count.unwrap_or(0) > 0
                || usage.thoughts_token_count.unwrap_or(0) > 0
        });
        billed
            || self.candidates.iter().any(|cand| {
                cand.finish_reason.as_deref().is_some_and(|r| !r.is_empty())
                    || cand.content.as_ref().is_some_and(|c| !c.parts.is_empty())
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPromptFeedback {
    #[serde(default)]
    block_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    #[serde(default)]
    pub(super) content: Option<GeminiContent>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiContent {
    #[serde(default)]
    pub(super) parts: Vec<GeminiPart>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiPart {
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    thought: Option<bool>,
    #[serde(default)]
    inline_data: Option<GeminiInlineData>,
    #[serde(default)]
    function_call: Option<GeminiFunctionCall>,
    #[serde(default, alias = "thought_signature")]
    thought_signature: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiInlineData {
    #[serde(default)]
    pub(super) mime_type: String,
    #[serde(default)]
    data: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionCall {
    #[serde(default)]
    pub(super) id: Option<String>,
    pub(super) name: String,
    #[serde(default)]
    args: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    #[serde(default)]
    prompt_token_count: Option<u64>,
    #[serde(default)]
    candidates_token_count: Option<u64>,
    #[serde(default)]
    thoughts_token_count: Option<u64>,
    #[serde(default)]
    cached_content_token_count: Option<u64>,
}

struct PendingGeminiCall {
    pub(super) name: String,
    args: Option<Value>,
    pub(super) id: Option<String>,
    thought_signature: Option<String>,
}

fn gemini_tool_arguments(args: Option<Value>, truncated: bool) -> Value {
    match args {
        Some(Value::Object(map)) => Value::Object(map),
        Some(Value::String(raw)) => Value::String(raw),
        Some(other) => Value::String(other.to_string()),
        None if truncated => Value::String(String::new()),
        None => json!({}),
    }
}

/// Builds the production decoder for [`crate::fuzzing`].
pub(crate) fn sse_decoder_for_fuzzing() -> impl SseDecoder {
    GeminiSseDecoder::new(None)
}

pub(super) struct GeminiSseDecoder {
    pub(super) secret: Option<SecretKey>,
    last_usage: Option<TokenUsage>,
    finish_reason: Option<FinishReason>,
    saw_tool_calls: bool,
    tool_call_count: usize,
    image_count: usize,
    /// Function calls held until `finishReason` is known, including when it
    /// arrives in a later SSE chunk.
    buffered_calls: Vec<PendingGeminiCall>,
    saw_output: bool,
}

impl GeminiSseDecoder {
    pub(super) fn new(secret: Option<SecretKey>) -> Self {
        Self {
            secret,
            last_usage: None,
            finish_reason: None,
            saw_tool_calls: false,
            tool_call_count: 0,
            image_count: 0,
            buffered_calls: Vec::new(),
            saw_output: false,
        }
    }

    fn flush_buffered_calls(&mut self, out: &mut VecDeque<StreamPart>) {
        if self.finish_reason.is_none() {
            return;
        }
        let truncated = self
            .finish_reason
            .as_ref()
            .is_some_and(FinishReason::is_truncated);
        for call in self.buffered_calls.drain(..) {
            let arguments = gemini_tool_arguments(call.args, truncated);
            let provider_call_id = call
                .id
                .filter(|s| !s.is_empty())
                .unwrap_or_else(next_synthetic_call_id);
            let provider_state = call
                .thought_signature
                .filter(|s| !s.is_empty())
                .map(|sig| json!({ "thoughtSignature": sig }));
            self.saw_tool_calls = true;
            out.push_back(StreamPart::ToolCall {
                provider_call_id,
                name: call.name,
                arguments,
                provider_state,
            });
        }
    }
}

impl SseDecoder for GeminiSseDecoder {
    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<crate::http::Flow, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(crate::http::Flow::Continue);
        }

        let chunk: GeminiStreamChunk = serde_json::from_str(data).map_err(|e| {
            ProviderError::Protocol(format!(
                "Google Gemini: malformed SSE JSON ({})",
                truncate_message(&redact(&e.to_string(), self.secret.as_ref()))
            ))
        })?;

        self.saw_output |= chunk.has_output();

        if let Some(err_val) = chunk.error {
            let err_obj = err_val.as_object();
            let msg = err_obj
                .and_then(|o| o.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Gemini stream error");
            let code = err_obj
                .and_then(|o| o.get("code"))
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok());
            let err_status = err_obj
                .and_then(|o| o.get("status"))
                .and_then(Value::as_str);
            let err_reason = extract_error_reason(&err_val);
            return Err(classify_error_payload(
                "Google Gemini",
                code,
                None,
                None,
                err_status,
                err_reason,
                msg,
                retry_info_secs(&err_val),
                self.secret.as_ref(),
            ));
        }

        if let Some(usage) = chunk.usage_metadata {
            let reasoning = usage.thoughts_token_count.unwrap_or(0);
            let candidates = usage.candidates_token_count.unwrap_or(0);
            // Gemini always excludes thoughtsTokenCount from candidatesTokenCount, while
            // `TokenUsage::output_tokens` includes reasoning.
            self.last_usage = Some(TokenUsage {
                input_tokens: usage.prompt_token_count.unwrap_or(0),
                output_tokens: candidates.saturating_add(reasoning),
                reasoning_tokens: reasoning,
                cached_tokens: usage.cached_content_token_count.unwrap_or(0),
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            });
        }

        if chunk.candidates.is_empty() {
            if let Some(reason) = chunk
                .prompt_feedback
                .and_then(|pf| pf.block_reason)
                .filter(|r| !r.is_empty())
            {
                return Err(ProviderError::Protocol(format!(
                    "Google Gemini: prompt blocked ({reason})"
                )));
            }
            return Ok(crate::http::Flow::Continue);
        }

        if let Some(cand) = chunk.candidates.into_iter().next() {
            if let Some(content) = cand.content {
                for part in content.parts {
                    if let Some(text) = part.text
                        && !text.is_empty()
                    {
                        if part.thought == Some(true) {
                            out.push_back(StreamPart::Reasoning(text));
                        } else {
                            out.push_back(StreamPart::Text(text));
                        }
                    }
                    // Thinking models also stream draft images, marked as thoughts.
                    if let Some(inline) = part.inline_data
                        && part.thought != Some(true)
                        && inline.mime_type.starts_with("image/")
                        && self.image_count < MAX_GENERATED_IMAGES_PER_TURN
                    {
                        self.image_count += 1;
                        let attachment = image_from_base64(&inline.data, "Google Gemini")?;
                        out.push_back(StreamPart::Image(Box::new(attachment)));
                    }
                    if let Some(fc) = part.function_call {
                        self.tool_call_count += 1;
                        if self.tool_call_count > MAX_TOOL_CALLS_PER_TURN {
                            return Err(ProviderError::Protocol(format!(
                                "Google Gemini: tool calls per turn exceed limit of {MAX_TOOL_CALLS_PER_TURN}"
                            )));
                        }
                        if let Some(args) = &fc.args {
                            let arg_bytes =
                                serde_json::to_vec(args).map_or(usize::MAX, |v| v.len());
                            if arg_bytes > MAX_TOOL_CALL_ARG_BYTES {
                                return Err(ProviderError::Protocol(format!(
                                    "Google Gemini: tool call arguments exceed limit of {MAX_TOOL_CALL_ARG_BYTES} bytes"
                                )));
                            }
                        }
                        self.buffered_calls.push(PendingGeminiCall {
                            name: fc.name,
                            args: fc.args,
                            id: fc.id,
                            thought_signature: part.thought_signature,
                        });
                    }
                }
            }

            if let Some(reason) = cand.finish_reason.filter(|r| !r.is_empty()) {
                match reason.as_str() {
                    "STOP" => self.finish_reason = Some(FinishReason::Stop),
                    "MAX_TOKENS" => self.finish_reason = Some(FinishReason::Length),
                    "SAFETY"
                    | "RECITATION"
                    | "BLOCKLIST"
                    | "PROHIBITED_CONTENT"
                    | "SPII"
                    | "IMAGE_SAFETY"
                    | "IMAGE_PROHIBITED_CONTENT"
                    | "IMAGE_RECITATION" => {
                        self.finish_reason = Some(FinishReason::ContentFilter(reason));
                    }
                    "MALFORMED_FUNCTION_CALL" => {
                        return Err(ProviderError::Protocol(
                            "Google Gemini: model produced a malformed function call".into(),
                        ));
                    }
                    other => self.finish_reason = Some(FinishReason::Other(other.to_owned())),
                }
            }
            self.flush_buffered_calls(out);
        }

        Ok(crate::http::Flow::Continue)
    }

    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError> {
        if self.finish_reason.is_none() {
            return Err(ProviderError::Truncated(
                "Google Gemini: stream ended without finishReason".into(),
            ));
        }
        self.flush_buffered_calls(out);
        if let Some(usage) = self.last_usage.take() {
            out.push_back(StreamPart::Usage(usage));
        }
        let reason = finish_reason_for_turn(self.finish_reason.take(), self.saw_tool_calls);
        out.push_back(StreamPart::Finish(reason));
        Ok(())
    }

    fn saw_output(&self) -> bool {
        self.saw_output
    }
}
