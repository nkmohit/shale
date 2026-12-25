//! Decoder for the events of a streaming reply.

use std::collections::{HashMap, VecDeque};

use serde::Deserialize;
use serde_json::{Value, json};
use shale_core::provider::{SecretKey, TokenUsage};
use shale_core::web_search::WebSearchResult;

use crate::convert::{
    MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, next_synthetic_call_id, parse_tool_arguments,
};
use crate::error::{ProviderError, redact, truncate_message};
use crate::http::SseDecoder;
use crate::sse::SseEvent;
use crate::traits::{FinishReason, PAUSED_TURN_REASON, StreamPart, finish_reason_for_turn};

use super::messages::{CONTENT_BLOCKS_KEY, holds_fetched_text, is_web_search_block};

const MAX_ACTIVE_BLOCKS: usize = 256;

#[derive(Debug, Default, Deserialize)]
struct WireAnthropicUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

pub(super) enum ActiveBlock {
    /// Text already streamed out, kept with its citations only for replay.
    Text {
        text: String,
        citations: Vec<Value>,
    },
    /// A search Claude asked Anthropic to run; `block` is its start payload.
    ServerToolUse {
        block: Value,
        json_buf: String,
    },
    /// Results of a server-side search, which arrive complete.
    WebSearchResult(Value),
    Thinking {
        text: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        json_buf: String,
        initial_input: Option<Value>,
    },
    Ignored,
}

/// A `tool_use` block held until `message_stop`, when `stop_reason` is known.
struct PendingAnthropicTool {
    pub(super) id: String,
    name: String,
    json_buf: String,
    initial_input: Option<Value>,
    provider_state: Option<Value>,
}

/// Builds the production decoder for [`crate::fuzzing`], as for a request with
/// native web search, which also records the content blocks for replay.
pub(crate) fn sse_decoder_for_fuzzing() -> impl SseDecoder {
    AnthropicSseDecoder::new(None, true, false)
}

pub(super) struct AnthropicSseDecoder {
    pub(super) secret: Option<SecretKey>,
    pub(super) blocks: HashMap<usize, ActiveBlock>,
    thinking_blocks: Vec<Value>,
    /// Whether to keep `content` so the round can be sent back unchanged.
    record_content: bool,
    /// Finished content blocks in response order.
    pub(super) content: Vec<Value>,
    /// Whether this turn has already used native web search.
    saw_web_search: bool,
    pending_tools: Vec<PendingAnthropicTool>,
    emitted_tool_calls: bool,
    tool_call_count: usize,
    base_input_tokens: u64,
    cache_creation_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    saw_usage: bool,
    stop_reason: Option<FinishReason>,
    saw_message_stop: bool,
    saw_output: bool,
}

impl AnthropicSseDecoder {
    pub(super) fn new(
        secret: Option<SecretKey>,
        record_content: bool,
        saw_web_search: bool,
    ) -> Self {
        Self {
            secret,
            blocks: HashMap::new(),
            thinking_blocks: Vec::new(),
            record_content,
            content: Vec::new(),
            saw_web_search,
            pending_tools: Vec::new(),
            emitted_tool_calls: false,
            tool_call_count: 0,
            base_input_tokens: 0,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            saw_usage: false,
            stop_reason: None,
            saw_message_stop: false,
            saw_output: false,
        }
    }

    fn apply_usage(&mut self, usage: &WireAnthropicUsage) {
        self.saw_usage = true;
        if let Some(v) = usage.input_tokens {
            self.base_input_tokens = v;
        }
        if let Some(v) = usage.cache_creation_input_tokens {
            self.cache_creation_tokens = v;
        }
        if let Some(v) = usage.cache_read_input_tokens {
            self.cache_read_tokens = v;
        }
        if let Some(v) = usage.output_tokens {
            self.output_tokens = v;
        }
    }

    fn current_usage(&self) -> TokenUsage {
        // Anthropic excludes cache_read and cache_creation from `input_tokens`;
        // `shale-core` pricing expects `input_tokens` to be total input inclusive of cache.
        let total_input = self
            .base_input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_creation_tokens);
        TokenUsage {
            input_tokens: total_input,
            output_tokens: self.output_tokens,
            reasoning_tokens: 0,
            cached_tokens: self.cache_read_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            provider_cost_usd: None,
        }
    }

    fn map_stop_reason(reason: &str) -> FinishReason {
        match reason {
            "end_turn" | "stop_sequence" => FinishReason::Stop,
            "pause_turn" => FinishReason::Other(PAUSED_TURN_REASON.to_owned()),
            "max_tokens" => FinishReason::Length,
            "model_context_window_exceeded" => FinishReason::ContextWindow,
            "tool_use" => FinishReason::ToolCalls,
            "refusal" => FinishReason::ContentFilter(reason.to_owned()),
            other => FinishReason::Other(other.to_owned()),
        }
    }

    /// Keeps a finished block for replay when native web search is on.
    fn record_block(&mut self, block: Value) {
        if self.record_content {
            self.saw_web_search |= is_web_search_block(&block);
            self.content.push(block);
        }
    }

    /// Keeps a finished thinking block for replay.
    ///
    /// Search blocks are replayed within the turn but not stored with the
    /// message. Thinking that followed one is bound to it, so storing that
    /// thinking on the tool call would make every later message fail with 400.
    fn record_thinking(&mut self, block: Value) {
        self.record_block(block.clone());
        if !self.saw_web_search {
            self.thinking_blocks.push(block);
        }
    }

    /// Holds a finished or still-open `tool_use` block until `stop_reason` is known.
    ///
    /// `content_block_stop` always arrives before `message_delta`, so parsing
    /// arguments at block stop cannot tell a completed `{}` from a `max_tokens` or
    /// `model_context_window_exceeded` cutoff.
    fn queue_tool_use(
        &mut self,
        id: String,
        name: String,
        json_buf: String,
        initial_input: Option<Value>,
    ) {
        let id = if id.is_empty() {
            next_synthetic_call_id()
        } else {
            id
        };
        self.record_block(json!({ "type": "tool_use", "id": id }));
        let pending_thinking = std::mem::take(&mut self.thinking_blocks);
        let provider_state = if pending_thinking.is_empty() {
            None
        } else {
            Some(json!({ "thinking_blocks": pending_thinking }))
        };
        self.pending_tools.push(PendingAnthropicTool {
            id,
            name,
            json_buf,
            initial_input,
            provider_state,
        });
    }

    fn emit_pending_tools(&mut self, out: &mut VecDeque<StreamPart>) {
        let truncated = self
            .stop_reason
            .as_ref()
            .is_some_and(FinishReason::is_truncated);
        let replay_key = self.pending_tools.first().map(|tool| tool.id.clone());
        for tool in self.pending_tools.drain(..) {
            let arguments = if !tool.json_buf.trim().is_empty() {
                parse_tool_arguments(&tool.json_buf, truncated)
            } else if let Some(input) = tool.initial_input {
                match input {
                    Value::Object(_) => input,
                    other => Value::String(other.to_string()),
                }
            } else {
                parse_tool_arguments("", truncated)
            };
            self.emitted_tool_calls = true;
            out.push_back(StreamPart::ToolCall {
                provider_call_id: tool.id,
                name: tool.name,
                arguments,
                provider_state: tool.provider_state,
            });
        }
        let content = std::mem::take(&mut self.content);
        if let Some(provider_call_id) = replay_key
            && !content.is_empty()
        {
            out.push_back(StreamPart::ReplayState {
                provider_call_id,
                state: json!({ CONTENT_BLOCKS_KEY: content }),
            });
        }
    }
}

impl SseDecoder for AnthropicSseDecoder {
    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<crate::http::Flow, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(crate::http::Flow::Continue);
        }
        let val: Value = serde_json::from_str(data).map_err(|e| {
            ProviderError::Protocol(format!(
                "Anthropic: malformed SSE JSON ({})",
                redact(&e.to_string(), self.secret.as_ref())
            ))
        })?;

        let event_type = val
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        // `message_start` reports a placeholder `output_tokens` before anything is
        // generated, so output begins with the first content block.
        if event_type.starts_with("content_block") || event_type == "message_delta" {
            self.saw_output = true;
        }

        match event_type {
            "ping" => {}
            "message_start" => {
                if let Some(usage_val) = val.get("message").and_then(|m| m.get("usage"))
                    && let Ok(usage) =
                        serde_json::from_value::<WireAnthropicUsage>(usage_val.clone())
                {
                    self.apply_usage(&usage);
                }
            }
            "content_block_start" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if !self.blocks.contains_key(&index) && self.blocks.len() >= MAX_ACTIVE_BLOCKS {
                    return Err(ProviderError::Protocol(format!(
                        "Anthropic: active content blocks exceed limit of {MAX_ACTIVE_BLOCKS}"
                    )));
                }
                let cb = val.get("content_block").and_then(Value::as_object);
                let cb_type = cb
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if val.get("content_block").is_some_and(holds_fetched_text) {
                    out.push_back(StreamPart::WebResults);
                }
                let block = match cb_type {
                    "text" => {
                        let initial = cb
                            .and_then(|o| o.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !initial.is_empty() {
                            out.push_back(StreamPart::Text(initial.to_owned()));
                        }
                        ActiveBlock::Text {
                            text: initial.to_owned(),
                            citations: Vec::new(),
                        }
                    }
                    "server_tool_use" if self.record_content => ActiveBlock::ServerToolUse {
                        block: val["content_block"].clone(),
                        json_buf: String::new(),
                    },
                    "web_search_tool_result" if self.record_content => {
                        ActiveBlock::WebSearchResult(val["content_block"].clone())
                    }
                    "thinking" => {
                        let initial = cb
                            .and_then(|o| o.get("thinking"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let signature = cb
                            .and_then(|o| o.get("signature"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if !initial.is_empty() {
                            out.push_back(StreamPart::Reasoning(initial.clone()));
                        }
                        ActiveBlock::Thinking {
                            text: initial,
                            signature,
                        }
                    }
                    "redacted_thinking" => {
                        let data = cb
                            .and_then(|o| o.get("data"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        ActiveBlock::RedactedThinking { data }
                    }
                    "tool_use" => {
                        self.tool_call_count += 1;
                        if self.tool_call_count > MAX_TOOL_CALLS_PER_TURN {
                            return Err(ProviderError::Protocol(format!(
                                "Anthropic: tool calls per turn exceed limit of {MAX_TOOL_CALLS_PER_TURN}"
                            )));
                        }
                        let id = cb
                            .and_then(|o| o.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let name = cb
                            .and_then(|o| o.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let initial_input = cb
                            .and_then(|o| o.get("input"))
                            .filter(|v| match v {
                                Value::Object(map) => !map.is_empty(),
                                Value::Null => false,
                                _ => true,
                            })
                            .cloned();
                        if let Some(ref input) = initial_input {
                            let arg_bytes =
                                serde_json::to_vec(input).map_or(usize::MAX, |v| v.len());
                            if arg_bytes > MAX_TOOL_CALL_ARG_BYTES {
                                return Err(ProviderError::Protocol(format!(
                                    "Anthropic: tool call arguments exceed limit of {MAX_TOOL_CALL_ARG_BYTES} bytes"
                                )));
                            }
                        }
                        ActiveBlock::ToolUse {
                            id,
                            name,
                            json_buf: String::new(),
                            initial_input,
                        }
                    }
                    _ => ActiveBlock::Ignored,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(delta) = val.get("delta").and_then(Value::as_object) else {
                    return Ok(crate::http::Flow::Continue);
                };
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                match delta_type {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            if self.record_content
                                && let Some(ActiveBlock::Text { text, .. }) =
                                    self.blocks.get_mut(&index)
                            {
                                text.push_str(t);
                            }
                            out.push_back(StreamPart::Text(t.to_owned()));
                        }
                    }
                    "citations_delta" => {
                        if self.record_content
                            && let Some(citation) = delta.get("citation")
                            && let Some(ActiveBlock::Text { citations, .. }) =
                                self.blocks.get_mut(&index)
                        {
                            citations.push(citation.clone());
                        }
                        if let Some(citation) = delta.get("citation")
                            && let Some(url) = citation.get("url").and_then(Value::as_str)
                        {
                            let field = |name: &str| {
                                citation
                                    .get(name)
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned()
                            };
                            out.push_back(StreamPart::WebCitation(WebSearchResult {
                                title: field("title"),
                                url: url.to_owned(),
                                snippet: field("cited_text"),
                            }));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            if let Some(ActiveBlock::Thinking { text, .. }) =
                                self.blocks.get_mut(&index)
                            {
                                text.push_str(t);
                            }
                            out.push_back(StreamPart::Reasoning(t.to_owned()));
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig) = delta.get("signature").and_then(Value::as_str)
                            && let Some(ActiveBlock::Thinking { signature, .. }) =
                                self.blocks.get_mut(&index)
                        {
                            signature.push_str(sig);
                        }
                    }
                    "input_json_delta" => {
                        if let Some(part) = delta.get("partial_json").and_then(Value::as_str)
                            && let Some(
                                ActiveBlock::ToolUse { json_buf, .. }
                                | ActiveBlock::ServerToolUse { json_buf, .. },
                            ) = self.blocks.get_mut(&index)
                        {
                            if json_buf.len().saturating_add(part.len()) > MAX_TOOL_CALL_ARG_BYTES {
                                return Err(ProviderError::Protocol(format!(
                                    "Anthropic: tool call arguments exceed limit of {MAX_TOOL_CALL_ARG_BYTES} bytes"
                                )));
                            }
                            json_buf.push_str(part);
                            out.push_back(StreamPart::Progress);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = self.blocks.remove(&index) {
                    match block {
                        ActiveBlock::Thinking { text, signature } => {
                            if !signature.is_empty() {
                                self.record_thinking(json!({
                                    "type": "thinking",
                                    "thinking": text,
                                    "signature": signature,
                                }));
                            }
                        }
                        ActiveBlock::RedactedThinking { data } => {
                            if !data.is_empty() {
                                self.record_thinking(json!({
                                    "type": "redacted_thinking",
                                    "data": data,
                                }));
                            }
                        }
                        ActiveBlock::ToolUse {
                            id,
                            name,
                            json_buf,
                            initial_input,
                        } => self.queue_tool_use(id, name, json_buf, initial_input),
                        ActiveBlock::Text { text, citations } => {
                            // Anthropic rejects blank text blocks on input.
                            if !text.trim().is_empty() {
                                let mut block = json!({ "type": "text", "text": text });
                                if !citations.is_empty() {
                                    block["citations"] = Value::Array(citations);
                                }
                                self.record_block(block);
                            }
                        }
                        ActiveBlock::ServerToolUse {
                            mut block,
                            json_buf,
                        } => {
                            if let Ok(input @ Value::Object(_)) = serde_json::from_str(&json_buf) {
                                block["input"] = input;
                            } else if !block["input"].is_object() {
                                block["input"] = json!({});
                            }
                            self.record_block(block);
                        }
                        ActiveBlock::WebSearchResult(block) => self.record_block(block),
                        ActiveBlock::Ignored => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = val
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(Self::map_stop_reason(reason));
                }
                if let Some(usage_val) = val.get("usage")
                    && let Ok(usage) =
                        serde_json::from_value::<WireAnthropicUsage>(usage_val.clone())
                {
                    self.apply_usage(&usage);
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
                let mut open_indexes: Vec<usize> = self.blocks.keys().copied().collect();
                open_indexes.sort_unstable();
                for index in open_indexes {
                    if let Some(ActiveBlock::ToolUse {
                        id,
                        name,
                        json_buf,
                        initial_input,
                    }) = self.blocks.remove(&index)
                    {
                        self.queue_tool_use(id, name, json_buf, initial_input);
                    }
                }
                self.emit_pending_tools(out);
                if self.saw_usage {
                    out.push_back(StreamPart::Usage(self.current_usage()));
                }
                let reason =
                    finish_reason_for_turn(self.stop_reason.take(), self.emitted_tool_calls);
                out.push_back(StreamPart::Finish(reason));
                return Ok(crate::http::Flow::Done);
            }
            "error" => {
                let err_obj = val.get("error").and_then(Value::as_object);
                let err_type = err_obj
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let err_msg = err_obj
                    .and_then(|o| o.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");
                let clean = truncate_message(&redact(err_msg, self.secret.as_ref()));
                return Err(match err_type {
                    "authentication_error" | "permission_error" => ProviderError::Auth {
                        message: format!("Anthropic: {clean}"),
                    },
                    "rate_limit_error" => ProviderError::RateLimit {
                        retry_after_secs: None,
                        message: format!("Anthropic: {clean}"),
                    },
                    "overloaded_error" => ProviderError::Http {
                        status: 529,
                        message: format!("Anthropic: {clean}"),
                    },
                    "invalid_request_error" => ProviderError::Http {
                        status: 400,
                        message: format!("Anthropic: {clean}"),
                    },
                    "not_found_error" => ProviderError::Http {
                        status: 404,
                        message: format!("Anthropic: {clean}"),
                    },
                    "request_too_large" => ProviderError::Http {
                        status: 413,
                        message: format!("Anthropic: {clean}"),
                    },
                    _ => ProviderError::Http {
                        status: 500,
                        message: format!("Anthropic: {clean}"),
                    },
                });
            }
            _ => {}
        }

        Ok(crate::http::Flow::Continue)
    }

    fn on_eof(&mut self, _out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError> {
        if self.saw_message_stop {
            Ok(())
        } else {
            Err(ProviderError::Truncated(
                "Anthropic: stream ended before message_stop".into(),
            ))
        }
    }

    fn saw_output(&self) -> bool {
        self.saw_output
    }
}
