//! Anthropic Messages API streaming SSE client and paginated model listing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use shale_core::mcp::ToolCallRecord;
use shale_core::provider::{ModelInfo, ProviderConfig, ProviderKind, SecretKey, TokenUsage};
use shale_core::tree::{Message, Role};
use shale_core::web_search::WebSearchResult;
use tokio_util::sync::CancellationToken;

use crate::catalog::{
    AnthropicThinkingMode, anthropic_capabilities, anthropic_fallback_catalog,
    anthropic_max_output, anthropic_model, anthropic_supports_thinking,
    anthropic_supports_web_search,
};
use crate::convert::{
    MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, ToolImageRules, ToolImages, args_object,
    assistant_has_payload, assistant_replay_rounds, attachment_text, bare_model, call_id,
    has_origin, image_limits, inline_image, may_be_tool_image_rejection,
    message_matches_provider_model, next_synthetic_call_id, object_schema, parse_tool_arguments,
    reasoning_origin, system_text, tool_message_as_user, tool_message_is_empty, tool_replay_state,
};
use crate::error::{ProviderError, redact, truncate_message};
use crate::http::{
    DEFAULT_IDLE_TIMEOUT, FallbackUrl, HardenedClient, HttpClientPool, ReqCtx, RetryRule,
    SseDecoder, StreamRequest, build_provider_clients, drive_sse, join_url, sensitive_header,
    validate_base_url, with_api_version,
};
use crate::sse::{MAX_EVENT_BYTES, SseEvent};
use crate::traits::{
    ChatRequest, FinishReason, LlmProvider, PAUSED_TURN_REASON, PartStream, PromptReuse,
    StreamPart, finish_reason_for_turn,
};

/// Anthropic API version header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

const MAX_MODEL_PAGES: usize = 20;
const MAX_ACTIVE_BLOCKS: usize = 256;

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
const MAX_NATIVE_WEB_SEARCHES: u32 = 5;

/// Replay-state key holding the ordered content blocks of a tool round.
const CONTENT_BLOCKS_KEY: &str = "content_blocks";

/// Returns whether `block` belongs to a server-side web search.
fn is_web_search_block(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("server_tool_use" | "web_search_tool_result")
    )
}

/// Returns whether an earlier round of this turn already used native search.
fn replays_web_search(req: &ChatRequest) -> bool {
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
fn holds_fetched_text(block: &Value) -> bool {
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

/// Client for the Anthropic Messages API.
pub struct AnthropicProvider {
    /// See [`LlmProvider::reasoning_origin`].
    reasoning_origin: String,
    chat_base: FallbackUrl,
    models_base: FallbackUrl,
    api_key: Option<SecretKey>,
    stream_client: HardenedClient,
    meta_client: HardenedClient,
    idle_timeout: Duration,
    discovered_max_output: RwLock<HashMap<String, u32>>,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("base_url", &self.chat_base.current())
            .field("has_api_key", &self.api_key.is_some())
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

impl AnthropicProvider {
    /// Constructs a validated Anthropic client.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// `config.kind` is not [`ProviderKind::Anthropic`].
    pub fn new(config: &ProviderConfig, api_key: Option<SecretKey>) -> Result<Self, ProviderError> {
        Self::build(config, api_key, None, None)
    }

    /// Constructs a validated Anthropic client reusing hardened HTTP clients from `pool`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// `config.kind` is not [`ProviderKind::Anthropic`].
    pub fn new_with_pool(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, ProviderError> {
        Self::build(config, api_key, None, Some(pool))
    }

    /// Constructs a validated Anthropic client backed by a custom inner DNS
    /// resolver wrapped in [`crate::ValidatingDnsResolver`] (primarily for testing).
    ///
    /// Proxies are disabled so connect-time DNS validation always sees the
    /// target host, even when `HTTPS_PROXY` is set in the environment.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// `config.kind` is not [`ProviderKind::Anthropic`].
    pub fn new_with_resolver(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Self, ProviderError> {
        Self::build(config, api_key, Some(resolver), None)
    }

    fn build(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        resolver: Option<Arc<dyn Resolve>>,
        pool: Option<&HttpClientPool>,
    ) -> Result<Self, ProviderError> {
        if config.kind != ProviderKind::Anthropic {
            return Err(ProviderError::InvalidConfig(format!(
                "{} is not Anthropic",
                config.kind.display_name()
            )));
        }
        let api_key = api_key.filter(|k| !k.is_empty());
        let base_url = validate_base_url(config.kind, &config.base_url, api_key.is_some())?;
        // `ANTHROPIC_BASE_URL`, Zed's `api_url`, and most gateways document the
        // base without `/v1`, but some gateways serve `{base}/messages` directly.
        let chat_base = FallbackUrl::new(with_api_version(&base_url.url, "v1"), &base_url.url);
        let models_base = chat_base.for_other_endpoint();
        let bypass_proxy = base_url.bypass_proxy();
        let dns_policy = base_url.dns_policy(config.kind);
        let (stream_client, meta_client) = match (pool, resolver) {
            (Some(pool), None) => pool.get_or_build(bypass_proxy, dns_policy)?,
            (_, resolver) => build_provider_clients(bypass_proxy, None, dns_policy, resolver)?,
        };
        Ok(Self {
            reasoning_origin: reasoning_origin(config, &base_url),
            chat_base,
            models_base,
            api_key,
            stream_client,
            meta_client,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            discovered_max_output: RwLock::new(HashMap::new()),
        })
    }

    /// Overrides the per-chunk stream idle timeout (primarily for tests).
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Returns the discovered output token limit cached from `/v1/models` for `model`, if any.
    #[must_use]
    pub fn discovered_max_output(&self, model: &str) -> Option<u32> {
        let cache = self
            .discovered_max_output
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .get(model)
            .copied()
            .or_else(|| cache.get(&bare_model(model)).copied())
    }

    fn record_discovered_max_outputs(&self, discovered: &[(String, u32)]) {
        if discovered.is_empty() {
            return;
        }
        let mut cache = self
            .discovered_max_output
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, limit) in discovered {
            if *limit > 0 {
                cache.insert(id.clone(), *limit);
            }
        }
    }

    fn effective_max_output(&self, req: &ChatRequest) -> u32 {
        req.discovered_max_output_tokens
            .filter(|&n| n > 0)
            .or_else(|| self.discovered_max_output(&req.model))
            .unwrap_or_else(|| anthropic_max_output(&req.model))
    }

    fn label(&self) -> &'static str {
        ProviderKind::Anthropic.display_name()
    }

    fn build_headers(&self, accept_sse: bool) -> Result<HeaderMap, ProviderError> {
        let key = self.api_key.as_ref().ok_or_else(|| ProviderError::Auth {
            message: format!("{}: API key is not configured", self.label()),
        })?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        if accept_sse {
            headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        }
        let hv = sensitive_header("", key, self.label())?;
        headers.insert(HeaderName::from_static("x-api-key"), hv);
        Ok(headers)
    }

    fn build_request_body(
        &self,
        req: &ChatRequest,
        opts: RequestOptions,
    ) -> Result<BuiltRequestBody, ProviderError> {
        let caps = anthropic_capabilities(&req.model);
        let model_max = self.effective_max_output(req);
        let mut max_tokens = req
            .params
            .max_tokens
            .map(|m| m.max(1))
            .or(opts.max_tokens_override)
            .unwrap_or(model_max);

        let mut thinking_payload: Option<Value> = None;
        let mut output_config_payload: Option<Value> = None;

        if opts.allow_thinking
            && let Some(effort) = req.params.reasoning_effort
        {
            match caps.thinking_mode {
                AnthropicThinkingMode::Adaptive => {
                    // Preserve explicit `max_tokens` as requested; adaptive thinking shares the
                    // caller's `max_tokens` budget rather than enforcing a separate `budget_tokens`.
                    let mut thinking = Map::new();
                    thinking.insert("type".into(), Value::String("adaptive".into()));
                    if opts.allow_thinking_display {
                        thinking.insert("display".into(), Value::String("summarized".into()));
                    }
                    thinking_payload = Some(Value::Object(thinking));

                    let effort_str = anthropic_effort_str(effort);
                    if opts.allow_output_config && caps.effort_levels.contains(&effort_str) {
                        output_config_payload = Some(json!({ "effort": effort_str }));
                    }
                }
                AnthropicThinkingMode::Budget => {
                    let target: u32 = match effort {
                        shale_core::provider::ReasoningEffort::Low => 2_048,
                        shale_core::provider::ReasoningEffort::Medium => 8_192,
                        shale_core::provider::ReasoningEffort::High => 16_384,
                    };
                    // Only expand `max_tokens` when the caller left it unset; never
                    // silently raise an explicit user limit.
                    if req.params.max_tokens.is_none()
                        && opts.max_tokens_override.is_none()
                        && max_tokens < target.saturating_mul(2)
                    {
                        max_tokens = target.saturating_mul(2).min(model_max);
                    }
                    // Reserve at least half of `max_tokens` for the visible answer so
                    // high effort on a tight explicit limit (e.g. 4096) doesn't starve output.
                    let ceiling = max_tokens / 2;
                    if ceiling >= 1_024 {
                        let budget = target.clamp(1_024, ceiling);
                        thinking_payload = Some(json!({
                            "type": "enabled",
                            "budget_tokens": budget,
                        }));
                    }
                }
                AnthropicThinkingMode::None => {}
            }
        }

        let mut body = Map::new();
        body.insert("model".into(), Value::String(req.model.clone()));
        body.insert("max_tokens".into(), json!(max_tokens));
        body.insert("stream".into(), Value::Bool(true));

        let caching = opts.allow_prompt_caching && req.prompt_reuse != PromptReuse::OneOff;
        if let Some(sys) = system_text(&req.params, &req.messages) {
            let system = if caching {
                let mut block = json!({ "type": "text", "text": sys });
                mark_cache_breakpoint(&mut block);
                Value::Array(vec![block])
            } else {
                Value::String(sys)
            };
            body.insert("system".into(), system);
        }

        let mut serialized =
            serialize_messages(req, opts, &self.reasoning_origin, &self.chat_base.current())?;
        let cache_messages = match req.prompt_reuse {
            PromptReuse::Conversation => true,
            PromptReuse::Turn { cache_messages } => cache_messages,
            PromptReuse::OneOff => false,
        };
        if caching
            && cache_messages
            && let Some(block) = last_user_content_block(&mut serialized.messages)
        {
            mark_cache_breakpoint(block);
        }
        body.insert("messages".into(), Value::Array(serialized.messages));

        let thinking_active = thinking_payload.is_some();
        if let Some(thinking) = thinking_payload {
            body.insert("thinking".into(), thinking);
        }
        if let Some(output_config) = output_config_payload {
            body.insert("output_config".into(), output_config);
        }

        if !thinking_active && caps.allows_sampling_params {
            if opts.allow_temperature
                && let Some(temp) = req.params.temperature
            {
                let clamped = temp.clamp(0.0, 1.0);
                body.insert("temperature".into(), json!(clamped));
            }
            if opts.allow_top_p
                && let Some(top_p) = req.params.top_p
            {
                let clamped = top_p.clamp(0.0, 1.0);
                body.insert("top_p".into(), json!(clamped));
            }
        }

        if !req.tools.is_empty() || req.native_web_search {
            let mut tools: Vec<Value> = req
                .wire_tools()
                .map(|(wire_name, spec)| {
                    json!({
                        "name": wire_name,
                        "description": spec.description,
                        "input_schema": object_schema(&spec.input_schema),
                    })
                })
                .collect();
            if req.native_web_search {
                // The basic tool version calls search directly. Later versions
                // run it inside code execution, which needs container handling.
                tools.push(json!({
                    "type": "web_search_20250305",
                    "name": "web_search",
                    "max_uses": MAX_NATIVE_WEB_SEARCHES,
                }));
            }
            if caching && let Some(last_tool) = tools.last_mut() {
                mark_cache_breakpoint(last_tool);
            }
            body.insert("tools".into(), Value::Array(tools));
        }

        Ok(BuiltRequestBody {
            body: Value::Object(body),
            sent_prior_turn_thinking: serialized.sent_prior_turn_thinking,
            sent_any_thinking: serialized.sent_any_thinking,
            sent_tool_images: serialized.sent_tool_images,
        })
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
fn mark_cache_breakpoint(block: &mut Value) {
    if let Some(fields) = block.as_object_mut() {
        fields.insert("cache_control".into(), json!({ "type": "ephemeral" }));
    }
}

/// Last content block of the newest user message. User messages hold only text,
/// image and `tool_result` blocks, all of which accept `cache_control` (`thinking`
/// blocks, which do not, occur only in assistant messages).
fn last_user_content_block(messages: &mut [Value]) -> Option<&mut Value> {
    messages
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?
        .get_mut("content")?
        .as_array_mut()?
        .last_mut()
}

const fn anthropic_effort_str(effort: shale_core::provider::ReasoningEffort) -> &'static str {
    match effort {
        shale_core::provider::ReasoningEffort::Low => "low",
        shale_core::provider::ReasoningEffort::Medium => "medium",
        shale_core::provider::ReasoningEffort::High => "high",
    }
}

struct BuiltRequestBody {
    body: Value,
    sent_prior_turn_thinking: bool,
    sent_any_thinking: bool,
    sent_tool_images: bool,
}

struct SerializedMessages {
    messages: Vec<Value>,
    sent_prior_turn_thinking: bool,
    sent_any_thinking: bool,
    sent_tool_images: bool,
}

#[derive(Clone, Copy)]
struct RequestOptions {
    allow_temperature: bool,
    allow_top_p: bool,
    allow_thinking: bool,
    allow_thinking_display: bool,
    allow_output_config: bool,
    allow_prior_turn_thinking: bool,
    allow_thinking_blocks: bool,
    allow_tool_images: bool,
    allow_prompt_caching: bool,
    max_tokens_override: Option<u32>,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            allow_temperature: true,
            allow_top_p: true,
            allow_thinking: true,
            allow_thinking_display: true,
            allow_output_config: true,
            allow_prior_turn_thinking: true,
            allow_thinking_blocks: true,
            allow_tool_images: true,
            allow_prompt_caching: true,
            max_tokens_override: None,
        }
    }
}

/// Parses Anthropic's reported per-model output token ceiling from HTTP 400
/// messages such as:
/// `max_tokens: 128000 > 64000, which is the maximum allowed number of output tokens for <model>`.
fn parse_anthropic_max_tokens_limit(lower: &str) -> Option<u32> {
    let idx = lower.find("max_tokens")?;
    let after_key = &lower[idx + "max_tokens".len()..];
    let (prefix, after_gt) = after_key.split_once('>')?;
    // Guard against matching an unrelated `>` far away in the message.
    if prefix.len() > 64 {
        return None;
    }
    let digits: String = after_gt
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let parsed = digits.parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Monotonically steps down an automatic default `max_tokens` when an upstream
/// Anthropic-compatible server rejects a generous default with HTTP 400.
const fn step_down_default_max_tokens(current: u32) -> Option<u32> {
    if current > 16_384 {
        Some(16_384)
    } else if current > 8_192 {
        Some(8_192)
    } else if current > 4_096 {
        Some(4_096)
    } else {
        None
    }
}

/// Chooses the next strictly smaller `max_tokens` to retry with after HTTP 400.
/// Prefers the exact ceiling reported by Anthropic (`max_tokens: N > LIMIT`)
/// whenever it is strictly below `current`, and falls back to the fixed ladder
/// (`16,384 -> 8,192 -> 4,096`) for proxies that omit a numeric limit when
/// `allow_blind_ladder` is `true`.
fn next_step_down_max_tokens(current: u32, lower: &str, allow_blind_ladder: bool) -> Option<u32> {
    if let Some(reported) = parse_anthropic_max_tokens_limit(lower)
        && reported < current
    {
        return Some(reported);
    }
    if allow_blind_ladder {
        step_down_default_max_tokens(current)
    } else {
        None
    }
}

/// Returns `true` when an Anthropic HTTP 400 error message indicates a rejected
/// replayed `thinking` / `redacted_thinking` block (for example, a signature or
/// prefix-binding mismatch after `system` or `tools` changed between turns).
fn is_thinking_block_replay_error(lower: &str) -> bool {
    let mentions_thinking = lower.contains("thinking") || lower.contains("redacted_thinking");
    if !mentions_thinking {
        return false;
    }
    lower.contains("signature")
        || lower.contains("bound to")
        || lower.contains("prefix")
        || lower.contains("cannot be modified")
        || lower.contains("modified")
        || lower.contains("thinking block")
        || lower.contains("redacted_thinking")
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
fn serialize_messages(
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
                let blocks = build_user_blocks(&tool_message_as_user(msg))?;
                push_turn(&mut turns, "user", blocks);
            }
            Role::User => {
                let blocks = build_user_blocks(msg)?;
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

fn build_user_blocks(msg: &Message) -> Result<Vec<Value>, ProviderError> {
    let mut blocks = Vec::new();
    for att in &msg.attachments {
        if let Some(img) = inline_image(att, ProviderKind::Anthropic)? {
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

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    fn supports_native_web_search(&self, model: &str) -> bool {
        // Anthropic-compatible proxies often reject or ignore server tools, so
        // only the official API is trusted to run them.
        url::Url::parse(self.chat_base.current())
            .is_ok_and(|url| url.host_str() == Some("api.anthropic.com"))
            && anthropic_supports_web_search(model)
    }

    fn reasoning_origin(&self) -> Option<String> {
        Some(self.reasoning_origin.clone())
    }

    fn reports_native_web_results(&self) -> bool {
        true
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let Ok(headers) = self.build_headers(false) else {
            return Ok(anthropic_fallback_catalog());
        };
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };

        let mut models = Vec::new();
        let mut discovered_limits: Vec<(String, u32)> = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut after_id: Option<String> = None;

        for _ in 0..MAX_MODEL_PAGES {
            let path = match &after_id {
                Some(cursor) => format!(
                    "models?limit=1000&after_id={}",
                    url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>()
                ),
                None => "models?limit=1000".to_owned(),
            };
            let json = match self
                .models_base
                .get_json(
                    |base| {
                        self.meta_client
                            .get(join_url(base, &path))
                            .headers(headers.clone())
                    },
                    &ctx,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::debug!(error = %e, "anthropic model list failed; using fallback catalog");
                    self.record_discovered_max_outputs(&discovered_limits);
                    return Ok(if models.is_empty() {
                        anthropic_fallback_catalog()
                    } else {
                        models
                    });
                }
            };

            let page: AnthropicModelsPage = match serde_json::from_value(json) {
                Ok(p) => p,
                Err(_) => break,
            };
            for item in page.data {
                let id = item.id.trim();
                if id.is_empty() || !seen_ids.insert(id.to_owned()) {
                    continue;
                }
                let mut info = anthropic_model(id, item.display_name.as_deref().unwrap_or(""));
                if let Some(ctx_len) = item.max_input_tokens.filter(|&n| n > 0) {
                    info.context_window = ctx_len;
                }
                if let Some(max_out) = item.max_tokens.filter(|&n| n > 0) {
                    info.max_output_tokens = max_out;
                    discovered_limits.push((id.to_owned(), max_out));
                }
                models.push(info);
            }
            if !page.has_more {
                break;
            }
            match page.last_id {
                Some(id) if !id.is_empty() && seen_cursors.insert(id.clone()) => {
                    after_id = Some(id);
                }
                _ => break,
            }
        }

        self.record_discovered_max_outputs(&discovered_limits);

        if models.is_empty() {
            Ok(anthropic_fallback_catalog())
        } else {
            Ok(models)
        }
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<PartStream, ProviderError> {
        let headers = self.build_headers(true)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };

        let mut opts = RequestOptions::default();
        let mut attempts = 0;
        let (resp, body) = loop {
            let built = self.build_request_body(&req, opts)?;
            let sent_thinking = built.body.get("thinking").is_some();
            let sent_display = built
                .body
                .get("thinking")
                .and_then(|t| t.get("display"))
                .is_some();
            let sent_output_config = built.body.get("output_config").is_some();
            let sent_temp = built.body.get("temperature").is_some();
            let sent_top_p = built.body.get("top_p").is_some();

            match self
                .chat_base
                .send_request(
                    |base| {
                        self.stream_client
                            .post(join_url(base, "messages"))
                            .headers(headers.clone())
                            .json(&built.body)
                    },
                    &ctx,
                    &cancel,
                    &mut attempts,
                    Some(req.response_header_timeout),
                )
                .await
            {
                Ok(r) => break (r, built.body),
                Err(ProviderError::Http {
                    status,
                    ref message,
                }) if built.sent_tool_images && may_be_tool_image_rejection(status, message) => {
                    tracing::debug!(status, "retrying Anthropic request without tool images");
                    req.tool_image_report.set_refused();
                    opts.allow_tool_images = false;
                }
                Err(ProviderError::Http {
                    status: 400,
                    ref message,
                }) => {
                    // Best-effort matching on Anthropic's 400 error text (exact wording may
                    // change across API revisions). The loop is strictly bounded because each
                    // branch monotonically disables one RequestOptions flag and stops when no
                    // flag changes.
                    let lower = message.to_ascii_lowercase();
                    let mut changed = false;
                    let is_block_replay_err = is_thinking_block_replay_error(&lower);

                    // Anthropic-compatible servers may not know `cache_control`; caching is only
                    // an optimization, so retry without it before giving up anything else.
                    //
                    // If Anthropic rejects replayed thinking blocks (e.g. prefix/signature
                    // mismatch after system prompt or MCP tool changes between turns), strip
                    // prior-turn thinking blocks first while preserving active-turn thinking.
                    if opts.allow_prompt_caching && lower.contains("cache_control") {
                        opts.allow_prompt_caching = false;
                        changed = true;
                    } else if sent_display
                        && opts.allow_thinking_display
                        && lower.contains("display")
                    {
                        opts.allow_thinking_display = false;
                        changed = true;
                    } else if sent_output_config
                        && opts.allow_output_config
                        && (lower.contains("output_config") || lower.contains("effort"))
                    {
                        opts.allow_output_config = false;
                        changed = true;
                    } else if is_block_replay_err
                        && built.sent_prior_turn_thinking
                        && opts.allow_prior_turn_thinking
                    {
                        opts.allow_prior_turn_thinking = false;
                        changed = true;
                    } else if is_block_replay_err
                        && built.sent_any_thinking
                        && opts.allow_thinking_blocks
                    {
                        opts.allow_thinking_blocks = false;
                        changed = true;
                    } else if sent_thinking
                        && opts.allow_thinking
                        && (lower.contains("thinking")
                            || lower.contains("budget_tokens")
                            || lower.contains("adaptive"))
                    {
                        opts.allow_thinking = false;
                        changed = true;
                    } else if lower.contains("thinking")
                        && built.sent_prior_turn_thinking
                        && opts.allow_prior_turn_thinking
                    {
                        opts.allow_prior_turn_thinking = false;
                        changed = true;
                    } else if lower.contains("thinking")
                        && built.sent_any_thinking
                        && opts.allow_thinking_blocks
                    {
                        opts.allow_thinking_blocks = false;
                        changed = true;
                    }
                    let thinking_changed = changed;
                    let mentions_temp = lower.contains("temperature");
                    let mentions_top_p = lower.contains("top_p");
                    if mentions_temp && mentions_top_p && sent_temp && sent_top_p {
                        // Drop `top_p` first so the user's `temperature` is preserved.
                        if opts.allow_top_p {
                            opts.allow_top_p = false;
                            changed = true;
                        }
                    } else {
                        if mentions_temp && sent_temp && opts.allow_temperature {
                            opts.allow_temperature = false;
                            changed = true;
                        }
                        if mentions_top_p && sent_top_p && opts.allow_top_p {
                            opts.allow_top_p = false;
                            changed = true;
                        }
                    }
                    if req.params.max_tokens.is_none()
                        && lower.contains("max_tokens")
                        && let Some(cur) = built
                            .body
                            .get("max_tokens")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok())
                        && let Some(next) =
                            next_step_down_max_tokens(cur, &lower, !thinking_changed)
                    {
                        opts.max_tokens_override = Some(next);
                        changed = true;
                    }
                    if !changed {
                        return Err(ProviderError::Http {
                            status: 400,
                            message: message.clone(),
                        });
                    }
                }
                Err(e) => return Err(e),
            }
        };

        let request = StreamRequest {
            client: self.stream_client.clone(),
            // The form of the base URL that answered, since redirects are off.
            url: resp.url().to_string(),
            headers,
            body,
            label: self.label(),
            secret: self.api_key.clone(),
            attempts,
            retry: RetryRule::Transient,
            max_event_bytes: MAX_EVENT_BYTES,
            header_timeout: req.response_header_timeout,
        };
        let secret = self.api_key.clone();
        let (native, replays) = (req.native_web_search, replays_web_search(&req));
        Ok(drive_sse(
            resp,
            request,
            move || AnthropicSseDecoder::new(secret.clone(), native, replays),
            cancel,
            self.idle_timeout,
        ))
    }

    async fn health_check(&self) -> Result<bool, ProviderError> {
        let headers = self.build_headers(false)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };
        let result = self
            .models_base
            .get_json(
                |base| {
                    self.meta_client
                        .get(join_url(base, "models?limit=1"))
                        .headers(headers.clone())
                },
                &ctx,
            )
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(ProviderError::Network(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire deserialization & SSE decoder
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AnthropicModelsPage {
    #[serde(default)]
    data: Vec<AnthropicModelItem>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicModelItem {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    max_input_tokens: Option<u32>,
    #[serde(default, alias = "max_output_tokens")]
    max_tokens: Option<u32>,
}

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

enum ActiveBlock {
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
    id: String,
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

struct AnthropicSseDecoder {
    secret: Option<SecretKey>,
    blocks: HashMap<usize, ActiveBlock>,
    thinking_blocks: Vec<Value>,
    /// Whether to keep `content` so the round can be sent back unchanged.
    record_content: bool,
    /// Finished content blocks in response order.
    content: Vec<Value>,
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
    fn new(secret: Option<SecretKey>, record_content: bool, saw_web_search: bool) -> Self {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::tool_row_fixtures;
    use shale_core::{ConversationId, ModelParams, ProviderConfig};

    #[test]
    fn only_server_tool_results_with_content_count_as_fetched_text() {
        let search = |content: Value| json!({"type": "web_search_tool_result", "content": content});
        for fetched in [
            search(json!([{"type": "web_search_result"}])),
            json!({"type": "web_fetch_tool_result", "content": {"type": "web_fetch_result"}}),
        ] {
            assert!(holds_fetched_text(&fetched), "{fetched}");
        }
        for without in [
            json!({"type": "text", "text": "web_search_tool_result"}),
            json!({"type": "tool_use"}),
            json!({"type": "server_tool_use"}),
            search(json!([])),
            search(json!({"type": "web_search_tool_result_error"})),
            json!({"type": "web_search_tool_result"}),
        ] {
            assert!(!holds_fetched_text(&without), "{without}");
        }
    }

    #[test]
    fn versionless_base_urls_resolve_to_v1() {
        for base in [
            "https://api.anthropic.com",
            "https://api.anthropic.com/",
            "https://api.anthropic.com/v1",
        ] {
            let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
            cfg.base_url = base.into();
            let provider = AnthropicProvider::new(&cfg, None).expect("build anthropic provider");
            assert_eq!(
                provider.chat_base.current(),
                "https://api.anthropic.com/v1",
                "base {base}"
            );
        }
    }

    #[test]
    fn compacted_system_summary_is_preserved_in_anthropic_request() {
        let cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let provider = AnthropicProvider::new(&cfg, None).expect("build anthropic provider");
        let conv_id = ConversationId::new();
        let summary = Message::system(
            conv_id,
            None,
            "### Compacted Branch Summary\n## Key Decisions\n- Keep O(1) cache",
        );
        let follow_up = Message::user(conv_id, Some(summary.id), "What should we do next?");
        let params = ModelParams {
            system_prompt: Some("You are a concise Rust architect.".into()),
            ..ModelParams::default()
        };
        let req = ChatRequest::new("claude-sonnet-4-20250514", vec![summary, follow_up], params);

        let built = provider
            .build_request_body(&req, RequestOptions::default())
            .expect("build request body");
        let system = built.body["system"][0]["text"]
            .as_str()
            .expect("system text block");
        assert!(
            system.contains("You are a concise Rust architect."),
            "base system prompt missing: {system}"
        );
        assert!(
            system.contains("Compacted Branch Summary") && system.contains("Keep O(1) cache"),
            "compacted branch summary must be preserved in Anthropic system prompt: {system}"
        );
        let messages = built.body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
    }

    fn serialized(history: Vec<Message>) -> Vec<Value> {
        let req = ChatRequest::new("claude-sonnet-4-20250514", history, ModelParams::default());
        serialize_messages(
            &req,
            RequestOptions::default(),
            "",
            ProviderKind::Anthropic.default_base_url(),
        )
        .expect("serialize messages")
        .messages
    }

    #[test]
    fn imported_tool_row_reaches_the_model_as_user_text() {
        let messages = serialized(tool_row_fixtures::imported_history());
        let roles: Vec<_> = messages.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert_eq!(messages[0]["content"][1]["type"], "text");
        tool_row_fixtures::assert_framed(
            messages[0]["content"][1]["text"]
                .as_str()
                .expect("tool text"),
        );
        let blocks = messages
            .iter()
            .filter_map(|m| m["content"].as_array())
            .flatten();
        assert!(blocks.into_iter().all(|b| b["type"] == "text"));
    }

    #[test]
    fn imported_tool_row_never_becomes_an_unpaired_tool_result() {
        let messages = serialized(tool_row_fixtures::native_call_then_tool_row());
        assert_eq!(messages.len(), 3);
        let blocks = messages[2]["content"].as_array().expect("user blocks");
        let types: Vec<_> = blocks.iter().filter_map(|b| b["type"].as_str()).collect();
        assert_eq!(types, ["tool_result", "text", "text"]);
        assert_eq!(blocks[0]["tool_use_id"], "call_native");
        assert!(
            blocks[0]["content"]
                .as_str()
                .is_some_and(|text| text.contains("\nnative output\n</untrusted_text>"))
        );
        assert!(
            blocks[1]["text"]
                .as_str()
                .is_some_and(|t| t.contains("imported output"))
        );
    }
}
