//! Decoder for the chunks of a streaming reply.

use std::collections::{HashMap, VecDeque};

use serde::Deserialize;
use serde_json::{Map, Value};
use shale_core::provider::{ProviderKind, SecretKey, TokenUsage};

use crate::catalog::emits_inline_think;
use crate::convert::{
    MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, next_synthetic_call_id, parse_tool_arguments,
};
use crate::error::{
    ProviderError, classify_error_payload, extract_error_reason, redact, truncate_message,
};
use crate::http::{SseDecoder, retry_info_secs};
use crate::sse::{SseEvent, ThinkSegment, ThinkTagSplitter};
use crate::traits::{FinishReason, StreamPart, finish_reason_for_turn};

// ---------------------------------------------------------------------------
// Wire deserialization & SSE decoder
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ChunkEnvelope {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    pub(super) error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChunkChoice {
    #[serde(default)]
    delta: Option<ChunkDelta>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChunkDelta {
    #[serde(default)]
    pub(super) content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    pub(super) reasoning: Option<String>,
    /// Structured reasoning blocks (OpenRouter). Kept as raw JSON because the
    /// blocks must be sent back as received, including unknown keys.
    #[serde(default)]
    reasoning_details: Option<Value>,
    #[serde(default)]
    pub(super) tool_calls: Option<Vec<WireToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WireToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    pub(super) id: Option<String>,
    #[serde(default)]
    pub(super) function: Option<WireFunctionDelta>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WireFunctionDelta {
    #[serde(default)]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WireUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
    #[serde(default, deserialize_with = "deserialize_opt_cost")]
    cost: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_cost_details")]
    #[allow(dead_code)]
    cost_details: Option<WireCostDetails>,
}

#[derive(Debug, Default, Deserialize)]
#[allow(dead_code)]
pub(super) struct WireCostDetails {
    #[serde(default, deserialize_with = "deserialize_opt_cost")]
    pub(super) upstream_inference_cost: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_cost")]
    pub(super) upstream_inference_prompt_cost: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_cost")]
    pub(super) upstream_inference_completions_cost: Option<f64>,
}

pub(super) fn normalize_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|usd| usd.is_finite() && *usd >= 0.0)
        .map(|usd| if usd == 0.0 { 0.0 } else { usd })
}

fn deserialize_opt_cost<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(normalize_cost(value.and_then(|v| v.as_f64())))
}

fn deserialize_opt_cost_details<'de, D>(
    deserializer: D,
) -> Result<Option<WireCostDetails>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value::<WireCostDetails>(v).ok()))
}

impl WireUsage {
    fn reasoning_tokens(&self) -> u64 {
        self.completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0)
    }

    pub(super) fn provider_cost_usd(&self) -> Option<f64> {
        normalize_cost(self.cost)
    }

    #[cfg(test)]
    pub(super) fn cost_details(&self) -> Option<&WireCostDetails> {
        self.cost_details.as_ref()
    }

    /// Output tokens including reasoning, as `TokenUsage::output_tokens` requires.
    ///
    /// OpenAI, OpenRouter, and DeepSeek count reasoning inside `completion_tokens`, so their
    /// total is prompt + completion. xAI reports it beside `completion_tokens`, so its total
    /// is prompt + completion + reasoning. The numbers decide and not the provider, because
    /// xAI is also reached through generic OpenAI-compatible endpoints and gateways. Without
    /// a total that shows otherwise, `completion_tokens` is taken as complete.
    pub(super) fn output_tokens(&self) -> u64 {
        let completion = self.completion_tokens.unwrap_or(0);
        let with_reasoning = completion.saturating_add(self.reasoning_tokens());
        let separate_total = self
            .prompt_tokens
            .unwrap_or(0)
            .saturating_add(with_reasoning);
        if self.total_tokens == Some(separate_total) {
            with_reasoning
        } else {
            completion
        }
    }
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

/// Collects the reasoning fields of one streamed response so that a tool-call
/// round can send them back to the server.
#[derive(Default)]
pub(super) struct ReasoningCapture {
    /// `None` until the server sends the field. An empty string is kept because
    /// servers that require `reasoning_content` require it even when empty.
    reasoning_content: Option<String>,
    pub(super) reasoning: String,
    reasoning_details: Vec<Value>,
}

impl ReasoningCapture {
    fn push_details(&mut self, details: Value) {
        let Value::Array(details) = details else {
            return;
        };
        for detail in details {
            let merged = self
                .reasoning_details
                .last_mut()
                .is_some_and(|last| merge_reasoning_detail(last, &detail));
            if !merged {
                self.reasoning_details.push(detail);
            }
        }
    }

    /// Takes the captured fields as `provider_state`, or `None` if there are none.
    fn take_state(&mut self) -> Option<Value> {
        let captured = std::mem::take(self);
        let mut state = Map::new();
        if let Some(text) = captured.reasoning_content
            && (!text.is_empty() || captured.reasoning.is_empty())
        {
            state.insert("reasoning_content".into(), Value::String(text));
        }
        if !captured.reasoning.is_empty() {
            state.insert("reasoning".into(), Value::String(captured.reasoning));
        }
        if !captured.reasoning_details.is_empty() {
            state.insert(
                "reasoning_details".into(),
                Value::Array(captured.reasoning_details),
            );
        }
        (!state.is_empty()).then_some(Value::Object(state))
    }
}

/// Appends a streamed `reasoning_details` fragment to `last` when both belong to
/// the same block, and returns whether it did.
///
/// Text and summary blocks arrive as many fragments, with the signature in the
/// final one. The signature covers the whole block, so the fragments are joined
/// again before replay. Encrypted and unknown blocks are never joined.
fn merge_reasoning_detail(last: &mut Value, fragment: &Value) -> bool {
    let (Some(last), Some(fragment)) = (last.as_object_mut(), fragment.as_object()) else {
        return false;
    };
    let kind = fragment.get("type").and_then(Value::as_str);
    let text_key = match kind {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => return false,
    };
    if last.get("type").and_then(Value::as_str) != kind {
        return false;
    }
    let is_other_block = ["index", "id"].iter().any(|key| {
        matches!(
            (last.get(*key), fragment.get(*key)),
            (Some(a), Some(b)) if !a.is_null() && !b.is_null() && a != b
        )
    });
    // A signature closes its block, even if the server omits `index` and `id`.
    let is_signed = last
        .get("signature")
        .and_then(Value::as_str)
        .is_some_and(|signature| !signature.is_empty());
    if is_other_block || is_signed {
        return false;
    }
    for (key, value) in fragment {
        if value.is_null() {
            continue;
        }
        if key == text_key
            && let (Some(Value::String(text)), Value::String(more)) = (last.get_mut(key), value)
        {
            text.push_str(more);
        } else {
            last.insert(key.clone(), value.clone());
        }
    }
    true
}

struct PendingToolCall {
    pub(super) id: String,
    pub(super) name: String,
    args: String,
}

impl PendingToolCall {
    pub(super) fn is_empty(&self) -> bool {
        self.name.is_empty() && self.args.is_empty()
    }
}

#[derive(Default)]
pub(super) struct ToolCallAccumulator {
    calls: Vec<PendingToolCall>,
    index_map: HashMap<usize, usize>,
}

impl ToolCallAccumulator {
    fn alloc_slot(&mut self, label: &str) -> Result<usize, ProviderError> {
        if self.calls.len() >= MAX_TOOL_CALLS_PER_TURN {
            return Err(ProviderError::Protocol(format!(
                "{label}: tool calls per turn exceed limit of {MAX_TOOL_CALLS_PER_TURN}"
            )));
        }
        let slot = self.calls.len();
        self.calls.push(PendingToolCall {
            id: String::new(),
            name: String::new(),
            args: String::new(),
        });
        Ok(slot)
    }

    pub(super) fn push(
        &mut self,
        delta: WireToolCallDelta,
        label: &str,
    ) -> Result<(), ProviderError> {
        let incoming_id = delta.id.filter(|s| !s.is_empty());
        let slot = match delta.index {
            Some(idx) => {
                if let Some(&existing_slot) = self.index_map.get(&idx) {
                    let existing_id = &self.calls[existing_slot].id;
                    let is_new_call = matches!(
                        (&incoming_id, existing_id.is_empty()),
                        (Some(new_id), false) if new_id != existing_id
                    );
                    if is_new_call {
                        let new_slot = self.alloc_slot(label)?;
                        self.index_map.insert(idx, new_slot);
                        new_slot
                    } else {
                        existing_slot
                    }
                } else {
                    let new_slot = self.alloc_slot(label)?;
                    self.index_map.insert(idx, new_slot);
                    new_slot
                }
            }
            None => {
                if let Some(ref new_id) = incoming_id {
                    if let Some(pos) = self.calls.iter().position(|c| c.id == *new_id) {
                        pos
                    } else {
                        self.alloc_slot(label)?
                    }
                } else if self.calls.is_empty() {
                    self.alloc_slot(label)?
                } else {
                    self.calls.len() - 1
                }
            }
        };

        let call = &mut self.calls[slot];
        if let Some(id) = incoming_id
            && call.id.is_empty()
        {
            call.id = id;
        }
        if let Some(func) = delta.function {
            if let Some(name) = func.name
                && !name.is_empty()
            {
                if call.name.is_empty() {
                    call.name = name;
                } else if call.name != name {
                    if call.name.len().saturating_add(name.len()) > MAX_TOOL_CALL_ARG_BYTES {
                        return Err(ProviderError::Protocol(format!(
                            "{label}: tool call name exceeds limit of {MAX_TOOL_CALL_ARG_BYTES} bytes"
                        )));
                    }
                    call.name.push_str(&name);
                }
            }
            if let Some(args) = func.arguments {
                if call.args.len().saturating_add(args.len()) > MAX_TOOL_CALL_ARG_BYTES {
                    return Err(ProviderError::Protocol(format!(
                        "{label}: tool call arguments exceed limit of {MAX_TOOL_CALL_ARG_BYTES} bytes"
                    )));
                }
                call.args.push_str(&args);
            }
        }
        Ok(())
    }

    /// Whether [`Self::drain_into`] would emit a call.
    fn has_calls(&self) -> bool {
        self.calls.iter().any(|call| !call.is_empty())
    }

    /// Emits every accumulated call. `round_state` is replay metadata for the
    /// whole round, so only the first call carries it.
    fn drain_into(
        &mut self,
        out: &mut VecDeque<StreamPart>,
        truncated: bool,
        mut round_state: Option<Value>,
    ) -> bool {
        let mut emitted = false;
        for call in self.calls.drain(..) {
            if call.is_empty() {
                continue;
            }
            let provider_call_id = if call.id.is_empty() {
                next_synthetic_call_id()
            } else {
                call.id
            };
            let arguments = parse_tool_arguments(&call.args, truncated);
            out.push_back(StreamPart::ToolCall {
                provider_call_id,
                name: call.name,
                arguments,
                provider_state: round_state.take(),
            });
            emitted = true;
        }
        self.index_map.clear();
        emitted
    }
}

/// Returns `true` when inline `<think>…</think>` splitting should be enabled
/// for responses from `kind` and `model`.
///
/// Local runtimes (`Ollama`, `LmStudio`) and self-hosted `OpenAiCompatible`
/// endpoints (vLLM, TGI, llama.cpp, LocalAI, etc.) frequently serve reasoning
/// models under custom aliases or model families that emit raw leading
/// `<think>` blocks, so leading-only splitting stays enabled for them.
/// Official `OpenAi` models never emit inline `<think>` tags. For `OpenRouter`,
/// splitting is restricted to model families matched by
/// [`emits_inline_think`] (e.g. DeepSeek-R1, DeepSeek-Reasoner, QwQ, Qwen3,
/// `*-think*` outside Claude/Gemini), so standard cloud models (`gpt-*`,
/// `claude-*`, `gemini-*`, `llama-*`, etc.) preserve literal `<think>` text
/// verbatim.
pub(super) fn should_split_inline_think(kind: ProviderKind, model: &str) -> bool {
    if kind == ProviderKind::OpenAi {
        return false;
    }
    if kind.is_local() || kind == ProviderKind::OpenAiCompatible {
        return true;
    }
    emits_inline_think(model)
}

/// Builds the production decoder for [`crate::fuzzing`].
///
/// The empty model id is deliberate: it leaves the per-kind default of
/// [`should_split_inline_think`] in charge, so `OpenAi` runs without inline
/// `<think>` splitting and local or self-hosted kinds run with it. The streams
/// contain tool calls, so the decoder runs as if the request had offered tools.
pub(crate) fn sse_decoder_for_fuzzing(kind: ProviderKind) -> impl SseDecoder {
    OpenAiSseDecoder::new(
        kind.display_name(),
        None,
        should_split_inline_think(kind, ""),
        true,
    )
}

pub(super) struct OpenAiSseDecoder {
    pub(super) label: &'static str,
    pub(super) secret: Option<SecretKey>,
    pub(super) think: Option<ThinkTagSplitter>,
    /// Whether the request offered tools. Without them, callers ignore tool calls.
    pub(super) offers_tools: bool,
    /// Refusal text sent so far. Text that turns out to be reasoning must not hide it.
    sent_refusal: String,
    pub(super) tool_calls: ToolCallAccumulator,
    pub(super) reasoning: ReasoningCapture,
    last_usage: Option<TokenUsage>,
    finish_reason: Option<FinishReason>,
    pub(super) finished: bool,
    saw_output: bool,
}

impl OpenAiSseDecoder {
    pub(super) fn new(
        label: &'static str,
        secret: Option<SecretKey>,
        enable_inline_think: bool,
        offers_tools: bool,
    ) -> Self {
        Self {
            label,
            secret,
            think: enable_inline_think.then(ThinkTagSplitter::new),
            offers_tools,
            sent_refusal: String::new(),
            tool_calls: ToolCallAccumulator::default(),
            reasoning: ReasoningCapture::default(),
            last_usage: None,
            finish_reason: None,
            finished: false,
            saw_output: false,
        }
    }

    fn emit_think_segments(&mut self, segs: Vec<ThinkSegment>, out: &mut VecDeque<StreamPart>) {
        for seg in segs {
            match seg {
                ThinkSegment::Text(t) if !t.is_empty() => out.push_back(StreamPart::Text(t)),
                ThinkSegment::Reasoning(r) if !r.is_empty() => {
                    out.push_back(StreamPart::Reasoning(r));
                }
                ThinkSegment::TextWasReasoning => {
                    out.push_back(StreamPart::TextWasReasoning);
                    // That moves all visible text, so send the refusal once more.
                    if !self.sent_refusal.is_empty() {
                        let refusal = std::mem::take(&mut self.sent_refusal);
                        out.push_back(StreamPart::Refusal(refusal));
                    }
                }
                _ => {}
            }
        }
    }

    fn finish_inline_think(&mut self, out: &mut VecDeque<StreamPart>) {
        if let Some(mut think) = self.think.take() {
            let mut tail = Vec::new();
            think.finish(&mut tail);
            self.emit_think_segments(tail, out);
        }
    }

    pub(super) fn finalize(&mut self, out: &mut VecDeque<StreamPart>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.offers_tools
            && self.tool_calls.has_calls()
            && let Some(mut think) = self.think.take()
        {
            let mut tail = Vec::new();
            think.finish_before_tool_call(&mut tail);
            self.emit_think_segments(tail, out);
        }
        self.finish_inline_think(out);

        let truncated = self
            .finish_reason
            .as_ref()
            .is_some_and(FinishReason::is_truncated);
        let had_tools = self
            .tool_calls
            .drain_into(out, truncated, self.reasoning.take_state());
        if let Some(usage) = self.last_usage.take() {
            out.push_back(StreamPart::Usage(usage));
        }
        let reason = finish_reason_for_turn(self.finish_reason.take(), had_tools);
        out.push_back(StreamPart::Finish(reason));
    }
}

impl SseDecoder for OpenAiSseDecoder {
    const BASE_URL_HINT: &'static str = " (often needs /v1)";

    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<crate::http::Flow, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(crate::http::Flow::Continue);
        }
        if data == "[DONE]" {
            self.finalize(out);
            return Ok(crate::http::Flow::Done);
        }

        // Parsing twice is limited to the few chunks before the first output.
        if !self.saw_output {
            self.saw_output = chunk_has_output(data);
        }
        let chunk: ChunkEnvelope = serde_json::from_str(data).map_err(|e| {
            ProviderError::Protocol(format!(
                "{}: malformed SSE JSON chunk ({})",
                self.label,
                truncate_message(&redact(&e.to_string(), self.secret.as_ref()))
            ))
        })?;

        if let Some(err_val) = chunk.error {
            let err_obj = err_val.as_object();
            let msg = match &err_val {
                Value::String(s) => s.as_str(),
                Value::Object(obj) => obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error"),
                _ => "upstream stream error",
            };
            let status = err_obj
                .and_then(|o| o.get("code"))
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok());
            let err_type = err_obj.and_then(|o| o.get("type")).and_then(Value::as_str);
            let err_code = err_obj.and_then(|o| o.get("code")).and_then(Value::as_str);
            let err_status = err_obj
                .and_then(|o| o.get("status"))
                .and_then(Value::as_str);
            let err_reason = extract_error_reason(&err_val);
            return Err(classify_error_payload(
                self.label,
                status,
                err_type,
                err_code,
                err_status,
                err_reason,
                msg,
                // Gemini's OpenAI-compatible endpoint also sends `RetryInfo`.
                retry_info_secs(&err_val),
                self.secret.as_ref(),
            ));
        }

        if let Some(usage) = chunk.usage {
            let prompt_details = usage.prompt_tokens_details.as_ref();
            let cached_tokens = prompt_details
                .and_then(|d| d.cached_tokens)
                .filter(|&n| n > 0)
                .or(usage.prompt_cache_hit_tokens)
                .unwrap_or(0);
            let cache_creation_tokens = prompt_details
                .and_then(|d| {
                    d.cache_write_tokens
                        .filter(|&n| n > 0)
                        .or(d.cache_creation_input_tokens.filter(|&n| n > 0))
                })
                .or(usage.cache_creation_input_tokens.filter(|&n| n > 0))
                .or(usage.cache_write_tokens.filter(|&n| n > 0))
                .unwrap_or(0);
            self.last_usage = Some(TokenUsage {
                input_tokens: usage.prompt_tokens.unwrap_or(0),
                output_tokens: usage.output_tokens(),
                reasoning_tokens: usage.reasoning_tokens(),
                cached_tokens,
                cache_creation_tokens,
                provider_cost_usd: usage.provider_cost_usd(),
            });
        }

        if let Some(choice) = chunk.choices.into_iter().next() {
            if let Some(delta) = choice.delta {
                if let Some(details) = delta.reasoning_details {
                    self.reasoning.push_details(details);
                }
                if let Some(text) = &delta.reasoning_content {
                    self.reasoning
                        .reasoning_content
                        .get_or_insert_default()
                        .push_str(text);
                }
                let explicit_reasoning =
                    delta
                        .reasoning_content
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            let text = delta.reasoning.filter(|s| !s.is_empty())?;
                            self.reasoning.reasoning.push_str(&text);
                            Some(text)
                        });
                if let Some(r) = explicit_reasoning {
                    self.finish_inline_think(out);
                    out.push_back(StreamPart::Reasoning(r));
                }
                if let Some(content) = delta.content
                    && !content.is_empty()
                {
                    if let Some(think) = self.think.as_mut() {
                        let mut segs = Vec::new();
                        think.push(&content, &mut segs);
                        self.emit_think_segments(segs, out);
                    } else {
                        out.push_back(StreamPart::Text(content));
                    }
                }
                if let Some(refusal) = delta.refusal
                    && !refusal.is_empty()
                {
                    // Refusals travel outside `content`, so they must not end or
                    // flush inline `<think>` splitting: the block (or a tag split
                    // across chunks) may resume in the next `content` delta, and
                    // flushing here would show that reasoning as the answer.
                    self.sent_refusal.push_str(&refusal);
                    out.push_back(StreamPart::Refusal(refusal));
                }
                if let Some(calls) = delta.tool_calls {
                    for tc in calls {
                        self.tool_calls.push(tc, self.label)?;
                        out.push_back(StreamPart::Progress);
                    }
                }
            }
            if let Some(reason) = choice.finish_reason
                && !reason.is_empty()
            {
                if reason == "error" {
                    return Err(ProviderError::Protocol(format!(
                        "{}: stream terminated with error finish_reason",
                        self.label
                    )));
                }
                self.finish_reason = Some(FinishReason::from_openai(&reason));
            }
        }

        Ok(crate::http::Flow::Continue)
    }

    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError> {
        if self.finish_reason.is_none() {
            self.finish_inline_think(out);
            return Err(ProviderError::Truncated(format!(
                "{}: stream ended before completion",
                self.label
            )));
        }
        self.finalize(out);
        Ok(())
    }

    fn saw_output(&self) -> bool {
        self.saw_output
    }

    fn on_abort(&mut self, out: &mut VecDeque<StreamPart>) {
        self.finish_inline_think(out);
    }
}

/// Whether a raw chunk carries model output or billed output tokens.
///
/// Reads the raw JSON instead of [`ChunkDelta`] so that fields Shale does not
/// display, such as encrypted reasoning, also count as output.
fn chunk_has_output(data: &str) -> bool {
    let Ok(chunk) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    let billed = chunk
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .is_some_and(|tokens| tokens > 0);
    let choices = chunk.get("choices").and_then(Value::as_array);
    billed
        || choices.into_iter().flatten().any(|choice| {
            // OpenRouter ends a failed stream with `finish_reason: "error"`.
            let finished = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| !reason.is_empty() && reason != "error");
            let delta = choice.get("delta").and_then(Value::as_object);
            finished
                || delta
                    .into_iter()
                    .flatten()
                    .any(|(field, value)| field != "role" && !is_blank_json(value))
        })
}

fn is_blank_json(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}
