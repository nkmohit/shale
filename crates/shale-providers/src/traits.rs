//! Unified provider trait, request, and streaming part types.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shale_core::events::DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS;
use shale_core::local_runtime::{KeepLoaded, LoadedModel, ServedContext};
use shale_core::mcp::McpToolSpec;
use shale_core::provider::{
    ModelInfo, ModelParams, ProviderKind, TokenUsage, is_image_generation_model,
};
use shale_core::tree::{Attachment, Message};
use shale_core::web_search::WebSearchResult;
use tokio_util::sync::CancellationToken;

use crate::convert::ToolImageReport;
use crate::error::ProviderError;
use crate::tool_names::{ToolNameMap, ToolRef};

/// Boxed stream of provider parts returned by [`LlmProvider::stream_chat`].
pub type PartStream = Pin<Box<dyn Stream<Item = Result<StreamPart, ProviderError>> + Send>>;

/// [`FinishReason::Other`] value for a turn the provider paused while running
/// its own server-side tools. The answer so far is valid but may be incomplete.
pub const PAUSED_TURN_REASON: &str = "pause_turn";

/// Why the model stopped generating.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Natural end of turn or stop sequence.
    Stop,
    /// Output token limit reached (response is truncated).
    Length,
    /// The model's context window is full (response is truncated). Unlike `Length`,
    /// asking for more text cannot help.
    ContextWindow,
    /// The model requested one or more tool calls.
    ToolCalls,
    /// Output blocked by a provider safety/content filter, or refused by the
    /// model. Holds the provider's own reason, such as `SAFETY` or `refusal`.
    ContentFilter(String),
    /// Any other provider-specific reason.
    Other(String),
}

/// Chooses the turn finish reason when tool-call deltas may also be present.
///
/// A length or context-window stop means the output was cut off, and a content-filter stop
/// means the provider aborted the turn. Either reason must survive tool-call
/// fragments so callers do not execute those calls.
pub(crate) fn finish_reason_for_turn(
    reported: Option<FinishReason>,
    saw_tool_calls: bool,
) -> FinishReason {
    match reported {
        Some(FinishReason::Length) => FinishReason::Length,
        Some(FinishReason::ContextWindow) => FinishReason::ContextWindow,
        Some(FinishReason::ContentFilter(reason)) => FinishReason::ContentFilter(reason),
        _ if saw_tool_calls => FinishReason::ToolCalls,
        Some(other) => other,
        None => FinishReason::Stop,
    }
}

impl FinishReason {
    /// Returns `true` if a token limit cut the response off.
    pub(crate) const fn is_truncated(&self) -> bool {
        matches!(self, Self::Length | Self::ContextWindow)
    }

    /// Maps an OpenAI-style `finish_reason` string.
    #[must_use]
    pub fn from_openai(reason: &str) -> Self {
        // Compatible servers differ in case and in their names for a natural end.
        // An unknown name is shown to the user as an early stop. `complete` is Cohere's
        // name for a normal end (https://docs.cohere.com/reference/chat).
        match reason.to_ascii_lowercase().as_str() {
            "stop" | "end_turn" | "eos" | "eos_token" | "stop_sequence" | "complete" => Self::Stop,
            "length" | "max_tokens" => Self::Length,
            "model_context_window_exceeded" => Self::ContextWindow,
            "tool_calls" | "function_call" | "tool_use" => Self::ToolCalls,
            "content_filter" | "safety" | "refusal" => Self::ContentFilter(reason.to_owned()),
            _ => Self::Other(reason.to_owned()),
        }
    }
}

/// One incremental unit of a streamed model response.
///
/// Providers emit zero or more `Text`/`Refusal`/`Reasoning`/`ToolCall` parts, then an
/// optional `Usage`, then exactly one `Finish` as the final item of a
/// successful stream.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamPart {
    /// The model is still writing something that is held back until it is complete, such as
    /// the arguments of a tool call. Sent only if no other part came for a while.
    Progress,
    /// Visible answer text delta.
    Text(String),
    /// All `Text` sent so far in this response was reasoning. Some servers stream
    /// `reasoning…</think>answer` without an opening tag, so only the closing tag
    /// shows it. Sent at most once.
    TextWasReasoning,
    /// Refusal text delta: the model's explanation of why it will not answer.
    ///
    /// Conversations show it like `Text`. Callers that use the answer as data
    /// (titles, summaries) must treat it as a failed request instead.
    Refusal(String),
    /// Reasoning / thinking text delta.
    Reasoning(String),
    /// A complete tool call.
    ///
    /// `name` is the provider wire name; resolve it with
    /// [`ChatRequest::resolve_tool`] / [`ToolNameMap::resolve`]. `arguments`
    /// is the parsed JSON object. Invalid JSON, a non-object value, or an
    /// empty buffer cut off by the output limit is a [`Value::String`] holding
    /// the raw text so the engine can return a tool-error result instead of
    /// executing. `provider_state` carries opaque
    /// replay metadata (Anthropic thinking blocks, Gemini `thoughtSignature`,
    /// OpenAI-compatible `reasoning_content` / `reasoning_details`).
    ToolCall {
        provider_call_id: String,
        name: String,
        arguments: Value,
        provider_state: Option<Value>,
    },
    /// The provider put text that it fetched from the web into the model's context.
    /// Sent when the text arrives, before anything the model writes from it, and also
    /// if the model never cites it.
    WebResults,
    /// A generated image, already validated against the attachment size and type limits.
    Image(Box<Attachment>),
    /// A web page cited by the provider's own server-side search.
    WebCitation(WebSearchResult),
    /// Replay metadata for the rest of this turn only. Follows the `ToolCall`
    /// parts; store it in [`ChatRequest::replay_state`] under
    /// `provider_call_id`, replacing any earlier entry, and do not persist it.
    /// Carries the full content of a response that used native web search.
    ReplayState {
        provider_call_id: String,
        state: Value,
    },
    /// Final (cumulative) token usage.
    Usage(TokenUsage),
    /// End of the response.
    Finish(FinishReason),
}

/// Which parts of a request a later request can repeat.
///
/// Providers that bill cache writes above the normal input price (Anthropic) use
/// this to skip writes that nothing could read. Others may ignore it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PromptReuse {
    /// The next turn repeats the whole prompt.
    #[default]
    Conversation,
    /// The newest user message holds text chosen for this turn, such as retrieved
    /// passages, so the next turn repeats only what comes before that message.
    Turn {
        /// Whether the messages are worth caching for another request of this turn's
        /// tool loop.
        cache_messages: bool,
    },
    /// Nothing follows this request (Quick Ask, Arena, title generation).
    OneOff,
}

/// A provider-agnostic chat completion request.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    /// Model identifier as understood by the provider.
    pub model: String,
    /// Conversation history (active path), oldest first.
    pub messages: Vec<Message>,
    /// Sampling and generation parameters.
    pub params: ModelParams,
    /// MCP tools offered to the model.
    pub tools: Vec<McpToolSpec>,
    /// Wire-name map for `tools` (kept in sync by [`ChatRequest::with_tools`]).
    pub tool_names: ToolNameMap,
    /// Opaque replay metadata keyed by `provider_call_id`, as previously
    /// returned in [`StreamPart::ToolCall::provider_state`] or
    /// [`StreamPart::ReplayState`]. Used to replay Anthropic thinking and web
    /// search blocks, Gemini thought signatures, and OpenAI-compatible reasoning
    /// fields within a tool loop.
    pub replay_state: HashMap<String, Value>,
    /// Optional discovered per-model output token ceiling from model discovery
    /// (`ModelInfo.max_output_tokens`). Providers that must send an explicit
    /// `max_tokens` field on every wire request (such as Anthropic) prefer this
    /// over hardcoded family heuristics when `params.max_tokens` is unset.
    pub discovered_max_output_tokens: Option<u32>,
    /// Whether the model catalog lists `model` as producing images
    /// ([`ModelInfo::supports_image_output`]). `None` when the model is not listed.
    pub image_output: Option<bool>,
    /// Whether the model accepts images. When `false` (the default), images
    /// returned by tools are described in text instead of being sent.
    pub supports_vision: bool,
    /// Filled in while the request is sent, for telling the user which images
    /// returned by tools the model did not get.
    pub tool_image_report: ToolImageReport,
    /// Ask the provider to run its own server-side web search. Only set this
    /// when [`LlmProvider::supports_native_web_search`] returns `true`.
    pub native_web_search: bool,
    /// Asks the provider to turn thinking off, or down to its lowest level when it cannot be
    /// turned off. Meant for short utility calls, where thinking would use up the output limit.
    /// Only honoured when `params.reasoning_effort` is unset.
    pub minimize_reasoning: bool,
    /// Set by the provider when the server refused `tools` and the request was sent without
    /// them. Shared between clones, so the caller can read it after [`LlmProvider::stream_chat`].
    tools_rejected: Arc<AtomicBool>,
    /// How much of this prompt later requests can repeat.
    pub prompt_reuse: PromptReuse,
    /// Longest wait for response headers on each HTTP attempt. Separate from
    /// the per-chunk idle timeout, which only starts once headers arrive.
    pub response_header_timeout: Duration,
    /// Context size to run the model with, or `None` to let the server choose. Only
    /// Ollama accepts one per request.
    pub num_ctx: Option<u32>,
    /// How long the server keeps the model in memory afterwards. Ollama only.
    pub keep_loaded: KeepLoaded,
}

impl ChatRequest {
    /// Creates a request without tools.
    #[must_use]
    pub fn new(model: impl Into<String>, messages: Vec<Message>, params: ModelParams) -> Self {
        Self {
            model: model.into(),
            messages,
            params,
            tools: Vec::new(),
            tool_names: ToolNameMap::default(),
            replay_state: HashMap::new(),
            discovered_max_output_tokens: None,
            image_output: None,
            supports_vision: false,
            tool_image_report: ToolImageReport::default(),
            native_web_search: false,
            minimize_reasoning: false,
            tools_rejected: Arc::default(),
            prompt_reuse: PromptReuse::default(),
            response_header_timeout: Duration::from_secs(u64::from(
                DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            )),
            num_ctx: None,
            keep_loaded: KeepLoaded::ServerDefault,
        }
    }

    /// Records whether the model generates images, as known to the caller.
    #[must_use]
    pub const fn with_image_output(mut self, image_output: bool) -> Self {
        self.image_output = Some(image_output);
        self
    }

    /// Returns `true` when this request should produce an image: what the caller
    /// recorded, or else whether the id belongs to a known image family.
    #[must_use]
    pub fn wants_image_output(&self) -> bool {
        self.image_output
            .unwrap_or_else(|| is_image_generation_model(&self.model))
    }

    /// Sets [`ChatRequest::minimize_reasoning`].
    #[must_use]
    pub const fn with_minimized_reasoning(mut self, minimize: bool) -> Self {
        self.minimize_reasoning = minimize;
        self
    }

    /// Records that the server refused the offered tools for this model.
    pub(crate) fn mark_tools_rejected(&self) {
        self.tools_rejected.store(true, Ordering::Release);
    }

    /// Whether the server refused the offered tools because the model cannot use them.
    #[must_use]
    pub fn tools_were_rejected(&self) -> bool {
        self.tools_rejected.load(Ordering::Acquire)
    }

    /// Attaches MCP tools and rebuilds the wire-name map.
    #[must_use]
    pub fn with_tools(mut self, tools: Vec<McpToolSpec>) -> Self {
        self.tool_names = ToolNameMap::new(&tools);
        self.tools = tools;
        self
    }

    /// Attaches replay metadata keyed by provider call id.
    #[must_use]
    pub fn with_replay_state(mut self, state: HashMap<String, Value>) -> Self {
        self.replay_state = state;
        self
    }

    /// Sets whether images returned by tools may be sent to the model.
    #[must_use]
    pub const fn with_vision(mut self, supports_vision: bool) -> Self {
        self.supports_vision = supports_vision;
        self
    }

    /// Declares how much of this prompt later requests can repeat.
    #[must_use]
    pub const fn with_prompt_reuse(mut self, reuse: PromptReuse) -> Self {
        self.prompt_reuse = reuse;
        self
    }

    /// Attaches a discovered per-model output token limit from model discovery.
    /// Zero values are treated as unknown (`None`).
    #[must_use]
    pub const fn with_discovered_max_output_tokens(mut self, limit: Option<u32>) -> Self {
        self.discovered_max_output_tokens = match limit {
            Some(n) if n > 0 => Some(n),
            _ => None,
        };
        self
    }

    /// Enables or disables the provider's server-side web search.
    #[must_use]
    pub const fn with_native_web_search(mut self, enabled: bool) -> Self {
        self.native_web_search = enabled;
        self
    }

    /// Overrides how long each HTTP attempt may wait for response headers.
    #[must_use]
    pub const fn with_response_header_timeout(mut self, timeout: Duration) -> Self {
        self.response_header_timeout = timeout;
        self
    }

    /// Sets the context size and residency for a model on an Ollama server.
    #[must_use]
    pub const fn with_local_runtime(
        mut self,
        num_ctx: Option<u32>,
        keep_loaded: KeepLoaded,
    ) -> Self {
        self.num_ctx = num_ctx;
        self.keep_loaded = keep_loaded;
        self
    }

    /// Resolves a model-returned tool wire name back to its MCP tool.
    #[must_use]
    pub fn resolve_tool(&self, wire_name: &str) -> Option<&ToolRef> {
        self.tool_names.resolve(wire_name)
    }

    /// Returns `(wire_name, spec)` pairs for every offered tool.
    pub fn wire_tools(&self) -> impl Iterator<Item = (String, &McpToolSpec)> {
        self.tools
            .iter()
            .map(|t| (self.tool_names.wire_name(&t.server_id, &t.name), t))
    }
}

/// A streaming LLM provider backend.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Provider family implemented by this client.
    fn kind(&self) -> ProviderKind;

    /// Names of the settings in `params` that the last accepted request to
    /// `model` left out because the server does not take them. Each one is
    /// returned once per model, so that the user can be told once.
    fn take_ignored_params(&self, _model: &str, _params: &ModelParams) -> Vec<&'static str> {
        Vec::new()
    }

    /// Whether this endpoint can run its own web search for `model`.
    fn supports_native_web_search(&self, _model: &str) -> bool {
        false
    }

    /// Fingerprint of the provider card and endpoint behind this client, stored as
    /// [`Message::reasoning_origin`] on the replies it writes.
    ///
    /// Stored reasoning is sent back only to the origin that wrote it. `None` means
    /// that the client has no origin, so its replies count as unknown.
    fn reasoning_origin(&self) -> Option<String> {
        None
    }

    /// Whether this client sends [`StreamPart::WebResults`] for its own web search.
    ///
    /// Return `true` only if every result is reported. Otherwise each reply to a
    /// request with [`ChatRequest::native_web_search`] counts as written from the web.
    fn reports_native_web_results(&self) -> bool {
        false
    }

    /// Lists models available from this provider.
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Starts a streaming chat completion.
    ///
    /// Pre-stream failures (bad status, auth, connect) are returned as `Err`;
    /// mid-stream failures arrive as an `Err` item, after which the stream ends.
    /// Cancelling `cancel` (or dropping the stream) closes the connection.
    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<PartStream, ProviderError>;

    /// Reads the context sizes of `models` from a local server, without loading any.
    ///
    /// Models without an answer are left out. Hosted providers return nothing.
    async fn model_contexts(&self, _models: &[String]) -> HashMap<String, ServedContext> {
        HashMap::new()
    }

    /// Models that a local server holds in memory. Asking does not load one.
    async fn loaded_models(&self) -> Result<Vec<LoadedModel>, ProviderError> {
        Ok(Vec::new())
    }

    /// Whether the server answers a prompt that is too long with an error. Others may
    /// drop the start of the prompt without saying so.
    async fn refuses_long_prompts(&self) -> bool {
        false
    }

    /// Whether the last chat had to use an API that takes neither a context size nor a
    /// residency from [`ChatRequest::with_local_runtime`].
    fn ignores_local_settings(&self) -> bool {
        false
    }

    /// Frees the memory of `model`, or of every loaded model if it is `None`.
    ///
    /// Returns the names of the models that were in memory. The server finishes running
    /// replies first.
    async fn unload_models(&self, _model: Option<&str>) -> Result<Vec<String>, ProviderError> {
        Err(ProviderError::InvalidConfig(format!(
            "{} does not run models on this computer",
            self.kind().display_name()
        )))
    }

    /// Checks reachability and credentials.
    ///
    /// Returns `Ok(true)` when the provider answered successfully, `Ok(false)`
    /// when it is unreachable, and `Err` for actionable failures such as
    /// rejected credentials.
    async fn health_check(&self) -> Result<bool, ProviderError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_finish_reasons_keep_the_provider_wording_and_accept_natural_end_synonyms() {
        for natural in ["stop", "STOP", "eos_token", "stop_sequence", "COMPLETE"] {
            assert_eq!(FinishReason::from_openai(natural), FinishReason::Stop);
        }
        for blocked in ["content_filter", "SAFETY", "refusal"] {
            assert_eq!(
                FinishReason::from_openai(blocked),
                FinishReason::ContentFilter(blocked.into())
            );
        }
        assert_eq!(
            FinishReason::from_openai("Insufficient_Resource"),
            FinishReason::Other("Insufficient_Resource".into())
        );
    }
}
