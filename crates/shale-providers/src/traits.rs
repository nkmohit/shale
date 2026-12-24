//! Unified provider trait, request, and streaming part types.

use std::collections::HashMap;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shale_core::events::DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS;
use shale_core::local_runtime::{KeepLoaded, LoadedModel, ServedContext};
use shale_core::mcp::McpToolSpec;
use shale_core::provider::{ModelInfo, ModelParams, ProviderKind, TokenUsage};
use shale_core::tree::Message;
use shale_core::web_search::WebSearchResult;
use tokio_util::sync::CancellationToken;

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
    /// The model requested one or more tool calls.
    ToolCalls,
    /// Output blocked by a provider safety/content filter.
    ContentFilter,
    /// Any other provider-specific reason.
    Other(String),
}

/// Chooses the turn finish reason when tool-call deltas may also be present.
///
/// A length stop means the output was cut off, and a content-filter stop means
/// the provider aborted the turn. Either reason must survive tool-call
/// fragments so callers do not execute those calls.
pub(crate) fn finish_reason_for_turn(
    reported: Option<FinishReason>,
    saw_tool_calls: bool,
) -> FinishReason {
    match reported {
        Some(FinishReason::Length) => FinishReason::Length,
        Some(FinishReason::ContentFilter) => FinishReason::ContentFilter,
        _ if saw_tool_calls => FinishReason::ToolCalls,
        Some(other) => other,
        None => FinishReason::Stop,
    }
}

impl FinishReason {
    /// Maps an OpenAI-style `finish_reason` string.
    #[must_use]
    pub fn from_openai(reason: &str) -> Self {
        match reason {
            "stop" | "end_turn" | "eos" => Self::Stop,
            "length" | "max_tokens" | "model_context_window_exceeded" => Self::Length,
            "tool_calls" | "function_call" | "tool_use" => Self::ToolCalls,
            "content_filter" | "safety" | "refusal" => Self::ContentFilter,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// One incremental unit of a streamed model response.
///
/// Providers emit zero or more `Text`/`Reasoning`/`ToolCall` parts, then an
/// optional `Usage`, then exactly one `Finish` as the final item of a
/// successful stream.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamPart {
    /// The model has started to answer, but the text is held back until it is
    /// known whether it is reasoning. Sent at most once, before that text, so
    /// that latency is measured from the arrival of the first token.
    OutputStarted,
    /// Visible answer text delta.
    Text(String),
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
    /// replay metadata (Anthropic thinking blocks, Gemini `thoughtSignature`).
    ToolCall {
        provider_call_id: String,
        name: String,
        arguments: Value,
        provider_state: Option<Value>,
    },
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
    /// The system prompt ends in text chosen for this turn, such as retrieved
    /// passages, so the next turn repeats only what comes before that text.
    Turn {
        /// Length of the leading part of `params.system_prompt` that later turns repeat.
        stable_system_bytes: usize,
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
    /// search blocks and Gemini thought signatures within a tool loop.
    pub replay_state: HashMap<String, Value>,
    /// Optional discovered per-model output token ceiling from model discovery
    /// (`ModelInfo.max_output_tokens`). Providers that must send an explicit
    /// `max_tokens` field on every wire request (such as Anthropic) prefer this
    /// over hardcoded family heuristics when `params.max_tokens` is unset.
    pub discovered_max_output_tokens: Option<u32>,
    /// Ask the provider to run its own server-side web search. Only set this
    /// when [`LlmProvider::supports_native_web_search`] returns `true`.
    pub native_web_search: bool,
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
            native_web_search: false,
            prompt_reuse: PromptReuse::default(),
            response_header_timeout: Duration::from_secs(u64::from(
                DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            )),
            num_ctx: None,
            keep_loaded: KeepLoaded::ServerDefault,
        }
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

    /// Whether this endpoint can run its own web search for `model`.
    fn supports_native_web_search(&self, _model: &str) -> bool {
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
