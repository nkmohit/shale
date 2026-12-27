//! Anthropic Messages API streaming SSE client and paginated model listing.

mod messages;
mod options;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use shale_core::outside_text::clean_outside_text;
use shale_core::provider::{ModelInfo, ProviderConfig, ProviderKind, SecretKey};
use tokio_util::sync::CancellationToken;

use crate::catalog::{
    AnthropicThinkingMode, anthropic_capabilities, anthropic_fallback_catalog,
    anthropic_max_output, anthropic_model, anthropic_supports_web_search,
};
use crate::convert::{
    bare_model, may_be_tool_image_rejection, object_schema, reasoning_origin, system_text,
};
use crate::error::ProviderError;
use crate::http::{
    DEFAULT_IDLE_TIMEOUT, FallbackUrl, HardenedClient, HttpClientPool, ReqCtx, RetryRule,
    StreamRequest, build_provider_clients, drive_sse, join_url, sensitive_header,
    validate_base_url, with_api_version,
};
use crate::sse::MAX_EVENT_BYTES;
use crate::traits::{ChatRequest, LlmProvider, PartStream, PromptReuse};

use messages::{
    BuiltRequestBody, MAX_NATIVE_WEB_SEARCHES, last_user_content_block, mark_cache_breakpoint,
    replays_web_search, serialize_messages,
};
use options::{
    RequestOptions, anthropic_effort_str, is_thinking_block_replay_error, next_step_down_max_tokens,
};
use stream::AnthropicSseDecoder;
pub(crate) use stream::sse_decoder_for_fuzzing;

/// Anthropic API version header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

const MAX_MODEL_PAGES: usize = 20;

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
            serialize_messages(req, opts, &self.reasoning_origin, self.chat_base.current())?;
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
                        "description": clean_outside_text(&spec.description),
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
