//! OpenAI and OpenAI-compatible provider client.
//!
//! Supports `OpenAi`, `OpenRouter`, `OpenAiCompatible`, `Ollama` (through its native
//! API, with `/v1` as the fallback), and `LmStudio`.

mod local_runtime;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use shale_core::ReplyPricing;
use shale_core::local_runtime::{LoadedModel, ServedContext};
use shale_core::provider::{
    LongContextPricing, ModelInfo, ModelParams, ModelPricing, ProviderConfig, ProviderKind,
    ReasoningEffort, SecretKey, TokenUsage, default_model_pricing, is_image_generation_model,
};
use shale_core::tree::{Message, Role};
use shale_core::vision::vision_support_by_name;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::catalog::{
    compat_meta, emits_inline_think, image_model, is_compat_chat_model, is_openai_chat_model,
    is_openai_reasoning_model, local_model, openai_meta,
};
use crate::convert::{
    MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, ToolImageRules, ToolImages,
    assistant_has_payload, assistant_replay_rounds, attachment_text, bare_model, call_id,
    has_origin, image_limits, inline_image, may_be_tool_image_rejection,
    message_matches_provider_model, next_synthetic_call_id, object_schema, parse_tool_arguments,
    reasoning_origin, system_text, tool_image_label, tool_message_as_user, tool_message_is_empty,
    tool_replay_state,
};
use crate::error::{ProviderError, redact, truncate_message};
use crate::http::{
    BaseUrl, DEFAULT_IDLE_TIMEOUT, HardenedClient, HttpClientPool, ReqCtx, RetryRule, SseDecoder,
    StreamRequest, build_provider_clients, drive_sse, get_json, join_url, retry_info_secs,
    send_request, sensitive_header, validate_base_url,
};
use crate::images::{ImageEndpoint, generate_images};
use crate::local_detect::{
    MODEL_CAPABILITY_TIMEOUT, load_model_capabilities, parse_lm_studio_models, parse_ollama_tags,
};
use crate::sse::{MAX_EVENT_BYTES, SseEvent, ThinkSegment, ThinkTagSplitter};
use crate::traits::{
    ChatRequest, FinishReason, LlmProvider, PartStream, StreamPart, finish_reason_for_turn,
};

pub use local_runtime::estimate_prompt_tokens;

/// Model, reasoning effort, and whether Shale asked for as little reasoning as possible: what a
/// server accepts can differ between them.
type RequestKey = (String, Option<ReasoningEffort>, bool);

fn request_key(req: &ChatRequest) -> RequestKey {
    (
        req.model.clone(),
        req.params.reasoning_effort,
        req.minimize_reasoning,
    )
}

/// Rules for tool images of the OpenAI-compatible provider at `base_url`.
fn tool_image_rules(kind: ProviderKind, base_url: &str) -> ToolImageRules {
    ToolImageRules {
        limits: image_limits(kind),
        max_request_bytes: shale_core::request_limits(kind, base_url, None).max_body_bytes,
        allow_in_errors: true,
    }
}

/// Client for OpenAI, OpenRouter, Ollama, LM Studio, and custom OpenAI-compatible servers.
pub struct OpenAiProvider {
    kind: ProviderKind,
    /// See [`LlmProvider::reasoning_origin`].
    reasoning_origin: String,
    /// Decides what listed models cost ([`ProviderConfig::reply_pricing`]).
    card: ProviderConfig,
    base_url: BaseUrl,
    api_key: Option<SecretKey>,
    stream_client: HardenedClient,
    meta_client: HardenedClient,
    idle_timeout: Duration,
    /// Request options that this endpoint accepted after it rejected others,
    /// so that only the first message pays for the extra round trips. The effort
    /// is part of the key because some models accept `temperature` only without
    /// reasoning.
    accepted_options: Mutex<HashMap<RequestKey, OpenAiRequestOptions>>,
    ignored_params: Mutex<IgnoredParams>,
    /// The last Ollama chat was only possible through `/v1`.
    native_chat_refused: AtomicBool,
}

/// Parameters that the user set but that accepted requests left out.
#[derive(Default)]
struct IgnoredParams {
    /// From the latest accepted request of each model and reasoning effort.
    latest: HashMap<RequestKey, Vec<&'static str>>,
    /// Model and parameter pairs that the user has been told about.
    reported: HashSet<(String, &'static str)>,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("kind", &self.kind)
            .field("base_url", &self.base_url.url)
            .field("has_api_key", &self.api_key.is_some())
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

impl OpenAiProvider {
    /// Constructs a validated client from [`ProviderConfig`] and an optional [`SecretKey`].
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// violates the HTTPS policy, or if `kind` is not an OpenAI-family provider.
    pub fn new(config: &ProviderConfig, api_key: Option<SecretKey>) -> Result<Self, ProviderError> {
        Self::build(config, api_key, None, None, None)
    }

    /// Constructs a validated client reusing hardened HTTP clients from `pool`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// violates the HTTPS policy, or if `kind` is not an OpenAI-family provider.
    pub fn new_with_pool(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, ProviderError> {
        Self::build(config, api_key, None, None, Some(pool))
    }

    /// Constructs a validated client backed by a custom inner DNS resolver
    /// wrapped in [`crate::ValidatingDnsResolver`] (primarily for testing).
    ///
    /// Proxies are disabled so connect-time DNS validation always sees the
    /// target host, even when `HTTPS_PROXY` is set in the environment.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// violates the HTTPS policy, or if `kind` is not an OpenAI-family provider.
    pub fn new_with_resolver(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Self, ProviderError> {
        Self::build(config, api_key, Some(resolver), None, None)
    }

    /// Like [`Self::new_with_resolver`], but sends every request through `proxy`
    /// after validating the target hostname.
    ///
    /// `proxy` is not included in errors because it may embed credentials.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] when the endpoint or `proxy` is
    /// invalid, or when `kind` is not an OpenAI-family provider.
    pub fn new_with_resolver_and_proxy(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        resolver: Arc<dyn Resolve>,
        proxy: &str,
    ) -> Result<Self, ProviderError> {
        Self::build(config, api_key, Some(resolver), Some(proxy), None)
    }

    fn build(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        resolver: Option<Arc<dyn Resolve>>,
        explicit_proxy: Option<&str>,
        pool: Option<&HttpClientPool>,
    ) -> Result<Self, ProviderError> {
        if !matches!(
            config.kind,
            ProviderKind::OpenAi
                | ProviderKind::OpenRouter
                | ProviderKind::OpenAiCompatible
                | ProviderKind::Ollama
                | ProviderKind::LmStudio
        ) {
            return Err(ProviderError::InvalidConfig(format!(
                "{} is not an OpenAI-compatible provider",
                config.kind.display_name()
            )));
        }
        let api_key = api_key.filter(|k| !k.is_empty());
        let base_url = validate_base_url(config.kind, &config.base_url, api_key.is_some())?;
        let bypass_proxy = config.kind.is_local() || base_url.bypass_proxy();
        let dns_policy = base_url.dns_policy(config.kind);
        let (stream_client, meta_client) = match (pool, explicit_proxy, resolver) {
            (Some(pool), None, None) => pool.get_or_build(bypass_proxy, dns_policy)?,
            (_, explicit_proxy, resolver) => {
                build_provider_clients(bypass_proxy, explicit_proxy, dns_policy, resolver)?
            }
        };
        Ok(Self {
            kind: config.kind,
            reasoning_origin: reasoning_origin(config, &base_url),
            card: config.clone(),
            base_url,
            api_key,
            stream_client,
            meta_client,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            accepted_options: Mutex::default(),
            ignored_params: Mutex::default(),
            native_chat_refused: AtomicBool::new(false),
        })
    }

    /// Overrides the per-chunk stream idle timeout (primarily for tests).
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    fn label(&self) -> &'static str {
        self.kind.display_name()
    }

    /// Normalized OpenAI-compatible API base (appends `/v1` for Ollama when absent).
    fn api_base(&self) -> String {
        let base = self.base_url.url.trim_end_matches('/');
        if self.kind == ProviderKind::Ollama && !base.ends_with("/v1") {
            format!("{base}/v1")
        } else {
            base.to_owned()
        }
    }

    /// Whether requests go to DeepSeek's own API rather than to another host
    /// that serves DeepSeek models.
    fn is_deepseek_api(&self) -> bool {
        reqwest::Url::parse(&self.base_url.url).is_ok_and(|url| {
            url.host_str()
                .is_some_and(|host| host == "deepseek.com" || host.ends_with(".deepseek.com"))
        })
    }

    /// Ollama native root URL (strips trailing `/v1` if configured).
    fn ollama_root(&self) -> String {
        self.base_url
            .url
            .trim_end_matches('/')
            .trim_end_matches("/v1")
            .to_owned()
    }

    fn require_key_if_needed(&self, for_model_list: bool) -> Result<(), ProviderError> {
        let needs_key = match self.kind {
            ProviderKind::OpenAi => true,
            ProviderKind::OpenRouter => !for_model_list,
            ProviderKind::OpenAiCompatible | ProviderKind::Ollama | ProviderKind::LmStudio => false,
            _ => true,
        };
        if needs_key && self.api_key.is_none() {
            return Err(ProviderError::Auth {
                message: format!("{}: API key is not configured", self.label()),
            });
        }
        Ok(())
    }

    fn build_headers(&self, accept_sse: bool) -> Result<HeaderMap, ProviderError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if accept_sse {
            headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        }
        if let Some(key) = &self.api_key {
            let hv = sensitive_header("Bearer ", key, self.label())?;
            headers.insert(AUTHORIZATION, hv);
        }
        if self.kind == ProviderKind::OpenRouter {
            headers.insert(
                HeaderName::from_static("http-referer"),
                HeaderValue::from_static("https://github.com/nkmohit/shale"),
            );
            headers.insert(
                HeaderName::from_static("x-title"),
                HeaderValue::from_static("Shale"),
            );
        }
        Ok(headers)
    }

    /// Whether `model` is hosted by OpenAI, directly or behind a gateway, and
    /// belongs to a reasoning family. Ollama and LM Studio serve local models,
    /// which take the ordinary parameters whatever they are called.
    fn is_reasoning_family(&self, model: &str) -> bool {
        !self.kind.is_local() && is_openai_reasoning_model(model)
    }

    /// Whether requests go to OpenAI itself, including its regional hosts such
    /// as `eu.api.openai.com`. The provider kind does not tell: its base URL can
    /// be changed, and a compatible provider can point at OpenAI.
    fn is_openai_address(&self) -> bool {
        Url::parse(&self.base_url.url).is_ok_and(|url| {
            url.host_str()
                .is_some_and(|host| host == "api.openai.com" || host.ends_with(".api.openai.com"))
        })
    }

    /// Options for the first attempt: what the endpoint accepted before, or
    /// else a guess from the model name.
    ///
    /// On an unknown server the name decides only how the limit is called. A
    /// value that the user set is left out there only after the server rejects
    /// it, because a gateway may accept it or the name may mean another model.
    fn initial_options(&self, req: &ChatRequest) -> OpenAiRequestOptions {
        let accepted = self
            .accepted_options
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&request_key(req))
            .copied();
        if let Some(options) = accepted {
            return options;
        }
        let mut options = OpenAiRequestOptions::default();
        if self.is_reasoning_family(&req.model) {
            options.token_cap = TokenCap::MaxCompletionTokens;
        }
        if self.is_openai_address()
            && openai_refuses_sampling(&req.model, req.params.reasoning_effort)
        {
            options.include_temperature = false;
            options.include_top_p = false;
        }
        options
    }

    fn build_request_body(
        &self,
        req: &ChatRequest,
        opts: OpenAiRequestOptions,
        tool_images: &ToolImages,
    ) -> Result<Value, ProviderError> {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(req.model.clone()));
        body.insert("stream".into(), Value::Bool(true));
        if opts.include_stream_options {
            body.insert("stream_options".into(), json!({ "include_usage": true }));
        }

        let origin = self.reasoning_origin.as_str();
        let reasoning_replay = if !opts.include_reasoning_replay {
            ReasoningReplay::Off
        } else if self.is_deepseek_api() && !req.tools.is_empty() {
            ReasoningReplay::EveryAssistantMessage { origin }
        } else {
            ReasoningReplay::ToolRounds { origin }
        };
        let messages = serialize_messages(req, self.kind, reasoning_replay, tool_images)?;
        body.insert("messages".into(), Value::Array(messages));

        if opts.include_temperature
            && let Some(temp) = req.params.temperature
        {
            body.insert("temperature".into(), json!(temp));
        }
        if opts.include_top_p
            && let Some(top_p) = req.params.top_p
        {
            body.insert("top_p".into(), json!(top_p));
        }
        if let Some(max_tokens) = req.params.max_tokens {
            body.insert(opts.token_cap.name().into(), json!(max_tokens.max(1)));
        }
        // Non-reasoning OpenAI models reject `reasoning_effort` with HTTP 400;
        // only forward it to reasoning models and to other OpenAI-compatible servers.
        if (self.kind != ProviderKind::OpenAi || self.is_reasoning_family(&req.model))
            && let Some(effort) = self.reasoning_effort_value(req, opts)
        {
            body.insert("reasoning_effort".into(), Value::String(effort));
        }

        if opts.include_tools && !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .wire_tools()
                .map(|(wire_name, spec)| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": wire_name,
                            "description": spec.description,
                            "parameters": object_schema(&spec.input_schema),
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }

        Ok(Value::Object(body))
    }

    /// The `reasoning_effort` to send: the user's choice, or the lowest level the server is
    /// expected to accept when the request asks for minimal reasoning.
    fn reasoning_effort_value(
        &self,
        req: &ChatRequest,
        opts: OpenAiRequestOptions,
    ) -> Option<String> {
        if !opts.include_reasoning_effort {
            return None;
        }
        if let Some(effort) = req.params.reasoning_effort {
            return Some(effort.to_string());
        }
        if !req.minimize_reasoning {
            return None;
        }
        // "none" comes first everywhere: on a model that does not think by default, "low" would
        // turn thinking on. gpt-oss always reasons and only knows low, medium and high.
        let can_turn_off =
            opts.allow_effort_none && !req.model.to_ascii_lowercase().contains("gpt-oss");
        Some(if can_turn_off { "none" } else { "low" }.to_owned())
    }

    /// Lists the models without asking the server about each model's capabilities.
    async fn fetch_model_listing(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.require_key_if_needed(true)?;
        let headers = self.build_headers(false)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };

        if self.kind == ProviderKind::Ollama {
            let tags_url = join_url(&self.ollama_root(), "api/tags");
            if let Ok(json) = get_json(
                || self.meta_client.get(&tags_url).headers(headers.clone()),
                &ctx,
            )
            .await
            {
                return Ok(parse_ollama_tags(&json));
            }
        }

        let url = join_url(&self.api_base(), "models");
        let json = get_json(|| self.meta_client.get(&url).headers(headers.clone()), &ctx).await?;
        let models = match self.kind {
            ProviderKind::OpenAi => parse_openai_models(&json),
            ProviderKind::OpenRouter => {
                let mut models = parse_openrouter_models(&json);
                // The default listing leaves out models that only output images. They
                // are an addition to the picker, so a failure here must not hide the
                // chat models.
                let images_url = format!("{url}?output_modalities=image");
                match get_json(
                    || self.meta_client.get(&images_url).headers(headers.clone()),
                    &ctx,
                )
                .await
                {
                    Ok(json) => {
                        let known: HashSet<String> = models.iter().map(|m| m.id.clone()).collect();
                        models.extend(
                            parse_openrouter_models(&json)
                                .into_iter()
                                .filter(|m| m.supports_image_output && !known.contains(&m.id)),
                        );
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "could not list OpenRouter image models");
                    }
                }
                models
            }
            ProviderKind::LmStudio => parse_lm_studio_models(&json),
            ProviderKind::Ollama => parse_ollama_v1_models(&json),
            _ => parse_compat_models(&self.card, &json),
        };
        Ok(models)
    }
}

/// Whether the server refused the request because the model cannot use tools. `lower` is the
/// lowercased server message.
fn refuses_tools(lower: &str) -> bool {
    [
        // Ollama, `server/images.go`.
        "does not support tools",
        // Perplexity `sonar`.
        "tool calling is not supported for this model",
        // Groq.
        "`tool calling` is not supported with this model",
        // SiliconFlow, code 20037.
        "function call is not supported for this model",
    ]
    .iter()
    .any(|refusal| lower.contains(refusal))
}

/// Whether OpenAI's own API is expected to refuse `temperature` and `top_p` for
/// `model` at this reasoning effort.
///
/// Its reasoning models accept both only at effort `none`. Shale never sends
/// that effort, so it applies only to the families that default to it: GPT-5.1,
/// GPT-5.2 and GPT-5.4. OpenAI states the refusal for GPT-5, for these three, and
/// for GPT-6 Astra, GPT-6.1 and GPT-6.2. For the others, such as `o4-mini` or
/// `gpt-5.5`, it is inferred from the fact that they reason by default.
///
/// Sources (read 2026-12-24): the guides for `gpt-5.2`, `gpt-5.4`, `gpt-6-astra`
/// and `gpt-6.2-astra` under
/// <https://developers.openai.com/api/docs/guides/latest-model>.
fn openai_refuses_sampling(model: &str, effort: Option<ReasoningEffort>) -> bool {
    let bare = bare_model(model);
    let reasons_only_on_request = ["gpt-5.1", "gpt-5.2", "gpt-5.4"]
        .iter()
        .any(|family| bare.starts_with(family));
    is_openai_reasoning_model(model) && (effort.is_some() || !reasons_only_on_request)
}

/// Parameters, by their Inspector names, that are set in `params` but are not
/// in the request `body`.
fn params_missing_from(body: &Value, params: &ModelParams) -> Vec<&'static str> {
    [
        (params.temperature.is_some(), "temperature", TEMPERATURE),
        (params.top_p.is_some(), "top_p", TOP_P),
        (
            params.reasoning_effort.is_some(),
            "reasoning_effort",
            REASONING_EFFORT,
        ),
    ]
    .into_iter()
    .filter(|(is_set, field, _)| *is_set && body.get(field).is_none())
    .map(|(_, _, name)| name)
    .collect()
}

const TEMPERATURE: &str = "Temperature";
const TOP_P: &str = "Top-p";
const REASONING_EFFORT: &str = "Reasoning effort";

/// Name of the request field that limits the generated tokens.
///
/// OpenAI's reasoning models accept only `max_completion_tokens`. Many other
/// servers document only `max_tokens`, and some ignore unknown fields, so the
/// newer name would silently lift the limit there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenCap {
    MaxTokens,
    MaxCompletionTokens,
}

impl TokenCap {
    const fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }

    const fn other(self) -> Self {
        match self {
            Self::MaxTokens => Self::MaxCompletionTokens,
            Self::MaxCompletionTokens => Self::MaxTokens,
        }
    }

    /// Whether `error_message` (lowercase) rejects this name. A message that
    /// also names the other field must name this one first, as in "Unsupported
    /// parameter: 'max_tokens' [...] Use 'max_completion_tokens' instead."
    fn is_rejected_by(self, error_message: &str) -> bool {
        let named_first = match (
            error_message.find(self.name()),
            error_message.find(self.other().name()),
        ) {
            (Some(this), Some(other)) => this < other,
            (this, _) => this.is_some(),
        };
        named_first && says_unsupported(error_message)
    }
}

/// Whether `error_message` (lowercase) says that a parameter is not supported
/// at all, and not that its value is out of range. OpenAI also answers 400
/// after generating (and billing) tokens when the limit was too low: "Could not
/// finish the message because max_tokens or model output limit was reached."
fn says_unsupported(error_message: &str) -> bool {
    const UNSUPPORTED: &[&str] = &[
        "unsupported",
        "not support",
        "n't support",
        "unrecognized",
        "unknown",
        "unexpected",
        "not permitted",
        "not allowed",
        "extra_forbidden",
        "deprecated",
    ];
    const OUT_OF_RANGE: &[&str] = &[
        "too large",
        "too small",
        "at most",
        "at least",
        "exceed",
        "limit",
        "maximum",
        "range",
        // Not a bare "must be", which also fits "'max_completion_tokens' must be
        // used instead".
        "must be less",
        "must be between",
        "must be <",
    ];
    let contains_any = |phrases: &[&str]| phrases.iter().any(|p| error_message.contains(p));
    contains_any(UNSUPPORTED) && !contains_any(OUT_OF_RANGE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpenAiRequestOptions {
    token_cap: TokenCap,
    include_stream_options: bool,
    include_tools: bool,
    /// Whether "none" may still be tried to turn thinking off for a minimized request.
    allow_effort_none: bool,
    include_reasoning_effort: bool,
    include_temperature: bool,
    include_top_p: bool,
    /// Whether assistant messages carry the reasoning captured from the model.
    include_reasoning_replay: bool,
}

impl Default for OpenAiRequestOptions {
    fn default() -> Self {
        Self {
            token_cap: TokenCap::MaxTokens,
            include_stream_options: true,
            include_tools: true,
            allow_effort_none: true,
            include_reasoning_effort: true,
            include_temperature: true,
            include_top_p: true,
            include_reasoning_replay: true,
        }
    }
}

/// Assistant-message fields that OpenAI-compatible servers use for reasoning.
///
/// The names are shared by the wire format and by `provider_state`, so each
/// field is sent back under exactly the name the server streamed it with.
const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_details"];

/// Sent to DeepSeek as `reasoning_content` when a message has none of its own.
///
/// The guide does not say what to send for replies of other models. Reports say
/// that V4 Pro rejects an empty string but accepts a space, which LiteLLM sends
/// too: <https://github.com/NousResearch/hermes-agent/pull/18263>.
const NO_REASONING_PLACEHOLDER: &str = " ";

/// Which assistant messages carry captured reasoning in a request.
///
/// `origin` is the target's [`LlmProvider::reasoning_origin`]. Only reasoning
/// written by the same origin and model is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReasoningReplay<'a> {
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
fn missing_history_reasoning_help(error_message: &str, body: &Value) -> Option<&'static str> {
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
fn rejects_replayed_reasoning(error_message: &str, body: &Value) -> bool {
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

fn serialize_messages(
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
                let tool_text = serialize_user_message(&tool_message_as_user(msg), provider)?;
                push_or_merge_user_message(&mut out, tool_text);
                last_is_tool_text = true;
            }
            Role::User => {
                let user = serialize_user_message(msg, provider)?;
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
fn push_or_merge_user_message(out: &mut Vec<Value>, mut message: Value) {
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

fn serialize_user_message(msg: &Message, provider: ProviderKind) -> Result<Value, ProviderError> {
    let mut images = Vec::new();
    for att in &msg.attachments {
        if let Some(img) = inline_image(att, provider)? {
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
    if images.is_empty() {
        return Ok(json!({ "role": "user", "content": text }));
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    for img in images {
        parts.push(image_part(img.mime_type, img.data_base64));
    }
    Ok(json!({ "role": "user", "content": parts }))
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn reasoning_origin(&self) -> Option<String> {
        Some(self.reasoning_origin.clone())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let mut models = self.fetch_model_listing().await?;
        if self.kind.is_local() {
            load_model_capabilities(
                &self.meta_client,
                self.kind,
                &self.base_url.url,
                &self.build_headers(false)?,
                &mut models,
                MODEL_CAPABILITY_TIMEOUT,
            )
            .await;
        }
        Ok(models)
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<PartStream, ProviderError> {
        self.require_key_if_needed(false)?;
        if req.wants_image_output() {
            return generate_images(
                ImageEndpoint {
                    client: &self.stream_client,
                    api_base: &self.api_base(),
                    headers: self.build_headers(false)?,
                    ctx: ReqCtx {
                        label: self.label(),
                        secret: self.api_key.as_ref(),
                        retry: RetryRule::OnlyIfNotStarted,
                    },
                },
                &req,
                &cancel,
            )
            .await;
        }
        let mut attempts = 0;
        let mut tool_images =
            ToolImages::select(&req, tool_image_rules(self.kind, &self.base_url.url));
        if self.kind == ProviderKind::Ollama {
            match self
                .stream_ollama_chat(&req, &cancel, &mut attempts, &mut tool_images)
                .await
            {
                // Some proxies in front of Ollama only offer `/v1` and answer 404, 405, 401
                // or 403 elsewhere. A missing model or a wrong key gives the same codes,
                // and `/v1` then reports it again.
                Err(
                    ProviderError::Http {
                        status: 404 | 405, ..
                    }
                    | ProviderError::Auth { .. },
                ) => tracing::debug!("no answer from Ollama's native chat API, trying /v1"),
                other => {
                    if other.is_ok() {
                        self.native_chat_refused.store(false, Ordering::Relaxed);
                    }
                    return other;
                }
            }
        }
        let url = join_url(&self.api_base(), "chat/completions");
        let headers = self.build_headers(true)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };

        let initial = self.initial_options(&req);
        let mut opts = initial;
        // The part of `opts` that holds for later requests too. A dropped
        // `reasoning_effort` does not: it can depend on the tools or the level.
        // Nor does a sampling parameter that was named next to another rejected
        // one, because it may only be listed as supported.
        let mut lasting = initial;
        // The error that caused the limit to be renamed.
        let mut rename_cause = None;
        let mut ignored_params;
        let (resp, body) = loop {
            let body = self.build_request_body(&req, opts, &tool_images)?;
            let sent_stream_options = body.get("stream_options").is_some();
            let sent_tools = body.get("tools").is_some();
            let sent_reasoning_effort = body.get("reasoning_effort").is_some();
            let sent_temperature = body.get("temperature").is_some();
            let sent_top_p = body.get("top_p").is_some();
            let sent_token_cap = body.get(opts.token_cap.name()).is_some();
            ignored_params = params_missing_from(&body, &req.params);

            match send_request(
                || {
                    self.stream_client
                        .post(&url)
                        .headers(headers.clone())
                        .json(&body)
                },
                &ctx,
                &cancel,
                &mut attempts,
                Some(req.response_header_timeout),
            )
            .await
            {
                Ok(r) => break (r, body),
                Err(ProviderError::Http {
                    status,
                    ref message,
                }) if !tool_images.is_empty()
                    && may_be_tool_image_rejection(status, message)
                    // The name of a model can contain "vision".
                    && !refuses_tools(&message.to_ascii_lowercase()) =>
                {
                    tracing::debug!(
                        provider = self.label(),
                        status,
                        "retrying OpenAI-compatible request without tool images"
                    );
                    req.tool_image_report.set_refused();
                    tool_images = ToolImages::default();
                }
                Err(ProviderError::Http {
                    status: status @ (400 | 422),
                    ref message,
                }) => {
                    let lower = message.to_ascii_lowercase();
                    let mut changed = false;
                    // A message that rejects the limit before it names anything
                    // else that was sent may list the rest as supported, so only
                    // the limit changes. At most one rename per request: if the
                    // new name is rejected too, the first answer is the useful one.
                    let sent_params = [
                        (sent_stream_options, "stream_options"),
                        (sent_reasoning_effort, "reasoning_effort"),
                        (sent_reasoning_effort, "reasoning effort"),
                        (sent_temperature, "temperature"),
                        (sent_top_p, "top_p"),
                        (opts.include_reasoning_replay, "reasoning_content"),
                        (opts.include_reasoning_replay, "reasoning_details"),
                    ];
                    let rejects_token_cap = sent_token_cap
                        && opts.token_cap.is_rejected_by(&lower)
                        && !sent_params.iter().any(|(sent, name)| {
                            *sent
                                && lower
                                    .find(name)
                                    .is_some_and(|at| Some(at) < lower.find(opts.token_cap.name()))
                        });
                    if rejects_token_cap {
                        if let Some(first_error) = rename_cause {
                            return Err(first_error);
                        }
                        rename_cause = Some(ProviderError::Http {
                            status,
                            message: message.clone(),
                        });
                        opts.token_cap = opts.token_cap.other();
                        lasting.token_cap = opts.token_cap;
                        tracing::debug!(
                            provider = self.label(),
                            status,
                            token_cap = opts.token_cap.name(),
                            "retrying OpenAI-compatible request with the other token limit name"
                        );
                        continue;
                    }
                    if sent_stream_options
                        && opts.include_stream_options
                        && lower.contains("stream_options")
                    {
                        opts.include_stream_options = false;
                        changed = true;
                    }
                    // Some servers refuse the whole request when the model has no tool support.
                    if sent_tools && refuses_tools(&lower) {
                        req.mark_tools_rejected();
                        opts.include_tools = false;
                        changed = true;
                    }
                    if sent_reasoning_effort
                        && req.params.reasoning_effort.is_some()
                        && opts.include_reasoning_effort
                        && (lower.contains("reasoning_effort")
                            || lower.contains("reasoning effort"))
                    {
                        opts.include_reasoning_effort = false;
                        changed = true;
                    }
                    let mentions_temp = lower.contains("temperature");
                    let mentions_top_p = lower.contains("top_p");
                    if mentions_temp && mentions_top_p && sent_temperature && sent_top_p {
                        if opts.include_top_p {
                            opts.include_top_p = false;
                            changed = true;
                        }
                    } else {
                        if mentions_temp && sent_temperature && opts.include_temperature {
                            opts.include_temperature = false;
                            lasting.include_temperature &= changed || !says_unsupported(&lower);
                            changed = true;
                        }
                        if mentions_top_p && sent_top_p && opts.include_top_p {
                            opts.include_top_p = false;
                            lasting.include_top_p &= changed || !says_unsupported(&lower);
                            changed = true;
                        }
                    }
                    // Some strict servers reject message fields they do not know.
                    // Losing reasoning continuity is better than failing the turn.
                    if !changed
                        && opts.include_reasoning_replay
                        && rejects_replayed_reasoning(&lower, &body)
                    {
                        opts.include_reasoning_replay = false;
                        changed = true;
                    }

                    // Shale picked this level itself, so it must not make the request fail.
                    // Servers word this refusal differently, and some do not name the parameter
                    // (Ollama 0.12.3: `think value "none" is not supported for this model`), so
                    // any refusal without another explanation steps down: "none", "low", unset.
                    if !changed && sent_reasoning_effort && req.params.reasoning_effort.is_none() {
                        if body["reasoning_effort"] == "none" {
                            opts.allow_effort_none = false;
                        } else {
                            opts.include_reasoning_effort = false;
                        }
                        changed = true;
                    }
                    if changed {
                        tracing::debug!(
                            provider = self.label(),
                            status,
                            include_stream_options = opts.include_stream_options,
                            include_tools = opts.include_tools,
                            include_reasoning_effort = opts.include_reasoning_effort,
                            include_temperature = opts.include_temperature,
                            include_top_p = opts.include_top_p,
                            include_reasoning_replay = opts.include_reasoning_replay,
                            token_cap = opts.token_cap.name(),
                            "retrying OpenAI-compatible request without unsupported parameters"
                        );
                        continue;
                    }
                    if let Some(help) = missing_history_reasoning_help(&lower, &body) {
                        tracing::warn!(
                            provider = self.label(),
                            status,
                            error = %message,
                            "server rejected a history without its own reasoning"
                        );
                        return Err(ProviderError::Http {
                            status,
                            message: format!("{}: {help}", self.label()),
                        });
                    }
                    return Err(ProviderError::Http {
                        status,
                        message: message.clone(),
                    });
                }
                Err(e) => return Err(e),
            }
        };

        if self.kind == ProviderKind::Ollama {
            self.native_chat_refused.store(true, Ordering::Relaxed);
        }
        let accepted_key = request_key(&req);
        if lasting != initial {
            self.accepted_options
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(accepted_key.clone(), lasting);
        }
        self.ignored_params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .latest
            .insert(accepted_key, ignored_params);

        let request = StreamRequest {
            client: self.stream_client.clone(),
            url,
            headers,
            body,
            label: self.label(),
            secret: self.api_key.clone(),
            attempts,
            retry: RetryRule::Transient,
            max_event_bytes: MAX_EVENT_BYTES,
            header_timeout: req.response_header_timeout,
        };
        let (label, secret) = (self.label(), self.api_key.clone());
        let split_think = should_split_inline_think(self.kind, &req.model);
        let offers_tools = !req.tools.is_empty();
        Ok(drive_sse(
            resp,
            request,
            move || OpenAiSseDecoder::new(label, secret.clone(), split_think, offers_tools),
            cancel,
            self.idle_timeout,
        ))
    }

    fn take_ignored_params(&self, model: &str, params: &ModelParams) -> Vec<&'static str> {
        let mut state = self
            .ignored_params
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let IgnoredParams { latest, reported } = &mut *state;
        let Some(ignored) = latest.get(&(model.to_owned(), params.reasoning_effort, false)) else {
            return Vec::new();
        };
        // A background request, such as a title, may have set other values.
        let is_set = |name: &str| match name {
            TEMPERATURE => params.temperature.is_some(),
            TOP_P => params.top_p.is_some(),
            _ => params.reasoning_effort.is_some(),
        };
        ignored
            .iter()
            .copied()
            .filter(|name| is_set(name) && reported.insert((model.to_owned(), *name)))
            .collect()
    }

    async fn model_contexts(&self, models: &[String]) -> HashMap<String, ServedContext> {
        self.local_model_contexts(models).await
    }

    async fn loaded_models(&self) -> Result<Vec<LoadedModel>, ProviderError> {
        if self.kind == ProviderKind::Ollama {
            return self.ollama_loaded_models().await;
        }
        Ok(Vec::new())
    }

    async fn refuses_long_prompts(&self) -> bool {
        self.kind == ProviderKind::Ollama && self.ollama_refuses_long_prompts().await
    }

    fn ignores_local_settings(&self) -> bool {
        self.native_chat_refused.load(Ordering::Relaxed)
    }

    async fn unload_models(&self, model: Option<&str>) -> Result<Vec<String>, ProviderError> {
        if self.kind == ProviderKind::Ollama {
            return self.unload_ollama_models(model).await;
        }
        Err(ProviderError::InvalidConfig(format!(
            "{} cannot unload models from Shale",
            self.label()
        )))
    }

    async fn health_check(&self) -> Result<bool, ProviderError> {
        match self.fetch_model_listing().await {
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
struct ChunkEnvelope {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<Value>,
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
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    /// Structured reasoning blocks (OpenRouter). Kept as raw JSON because the
    /// blocks must be sent back as received, including unknown keys.
    #[serde(default)]
    reasoning_details: Option<Value>,
    #[serde(default)]
    tool_calls: Option<Vec<WireToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct WireToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<WireFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct WireFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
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
}

impl WireUsage {
    fn reasoning_tokens(&self) -> u64 {
        self.completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0)
    }

    /// Output tokens including reasoning, as `TokenUsage::output_tokens` requires.
    ///
    /// OpenAI, OpenRouter, and DeepSeek count reasoning inside `completion_tokens`, so their
    /// total is prompt + completion. xAI reports it beside `completion_tokens`, so its total
    /// is prompt + completion + reasoning. The numbers decide and not the provider, because
    /// xAI is also reached through generic OpenAI-compatible endpoints and gateways. Without
    /// a total that shows otherwise, `completion_tokens` is taken as complete.
    fn output_tokens(&self) -> u64 {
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
struct ReasoningCapture {
    /// `None` until the server sends the field. An empty string is kept because
    /// servers that require `reasoning_content` require it even when empty.
    reasoning_content: Option<String>,
    reasoning: String,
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
    id: String,
    name: String,
    args: String,
}

impl PendingToolCall {
    fn is_empty(&self) -> bool {
        self.name.is_empty() && self.args.is_empty()
    }
}

#[derive(Default)]
struct ToolCallAccumulator {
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

    fn push(&mut self, delta: WireToolCallDelta, label: &str) -> Result<(), ProviderError> {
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
fn should_split_inline_think(kind: ProviderKind, model: &str) -> bool {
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

struct OpenAiSseDecoder {
    label: &'static str,
    secret: Option<SecretKey>,
    think: Option<ThinkTagSplitter>,
    /// Whether the request offered tools. Without them, callers ignore tool calls.
    offers_tools: bool,
    /// Refusal text sent so far. Text that turns out to be reasoning must not hide it.
    sent_refusal: String,
    tool_calls: ToolCallAccumulator,
    reasoning: ReasoningCapture,
    last_usage: Option<TokenUsage>,
    finish_reason: Option<FinishReason>,
    finished: bool,
    saw_output: bool,
}

impl OpenAiSseDecoder {
    fn new(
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

    fn finalize(&mut self, out: &mut VecDeque<StreamPart>) {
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
                redact(&e.to_string(), self.secret.as_ref())
            ))
        })?;

        if let Some(err_val) = chunk.error {
            let msg = match &err_val {
                Value::String(s) => s.clone(),
                Value::Object(obj) => obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error")
                    .to_owned(),
                _ => "upstream stream error".to_owned(),
            };
            let status = err_val
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok());
            let clean = truncate_message(&redact(&msg, self.secret.as_ref()));
            return Err(match status {
                Some(401 | 403) => ProviderError::Auth {
                    message: format!("{}: {clean}", self.label),
                },
                Some(code) => ProviderError::from_upstream_status(
                    code,
                    // Gemini's OpenAI-compatible endpoint also sends `RetryInfo`.
                    retry_info_secs(&err_val),
                    format!("{}: {clean}", self.label),
                ),
                None => ProviderError::Protocol(format!("{}: {clean}", self.label)),
            });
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

// ---------------------------------------------------------------------------
// Model-list parsers
// ---------------------------------------------------------------------------

fn parse_openai_models(json: &Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models: Vec<ModelInfo> = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if is_image_generation_model(id) {
                return Some(image_model(ProviderKind::OpenAi, id, id));
            }
            if !is_openai_chat_model(id) {
                return None;
            }
            let m = openai_meta(id);
            let context_window = positive_u32_field(
                item,
                &["context_window", "context_length", "max_context_length"],
            )
            .unwrap_or(m.context_window);
            let max_output_tokens =
                positive_u32_field(item, &["max_completion_tokens", "max_output_tokens"])
                    .unwrap_or(m.max_output_tokens);
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: ProviderKind::OpenAi,
                display_name: id.to_owned(),
                context_window,
                max_output_tokens,
                supports_vision: vision_support_by_name(ProviderKind::OpenAi, id),
                supports_tools: true,
                supports_reasoning: m.reasoning,
                supports_image_output: false,
                pricing: default_model_pricing(id),
            })
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

fn parse_openrouter_models(json: &Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let display_name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id)
                .to_owned();
            let fallback = compat_meta(id);
            let context_window = positive_u32_field(item, &["context_length", "context_window"])
                .unwrap_or(fallback.context_window);
            let max_output_tokens = item
                .get("top_provider")
                .and_then(|tp| {
                    positive_u32_field(tp, &["max_completion_tokens", "max_output_tokens"])
                })
                .or_else(|| {
                    positive_u32_field(item, &["max_completion_tokens", "max_output_tokens"])
                })
                .unwrap_or_else(|| fallback.max_output_tokens.min(context_window));
            let supports_vision = item
                .get("architecture")
                .and_then(|a| a.get("input_modalities"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")))
                })
                .or_else(|| vision_support_by_name(ProviderKind::OpenRouter, id));
            // Routers such as `openrouter/auto` list every modality they can reach but
            // are chat models.
            let supports_image_output = !id.starts_with("openrouter/")
                && item
                    .get("architecture")
                    .and_then(|a| a.get("output_modalities"))
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")))
                    });
            let supported_params = item.get("supported_parameters").and_then(Value::as_array);
            let supports_tools = supported_params
                .is_none_or(|arr| arr.iter().any(|p| p.as_str().is_some_and(|s| s == "tools")));
            let supports_reasoning = supported_params.is_some_and(|arr| {
                arr.iter().any(|p| {
                    p.as_str()
                        .is_some_and(|s| s == "reasoning" || s == "include_reasoning")
                })
            });
            // Replies store this price, so a paid model that is listed without one must not
            // get a guess from the built-in table.
            let pricing = parse_openrouter_pricing(item.get("pricing")).or_else(|| {
                default_model_pricing(id).filter(|rates| *rates == ModelPricing::free())
            });
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: ProviderKind::OpenRouter,
                display_name,
                context_window,
                max_output_tokens,
                supports_vision,
                supports_tools,
                supports_reasoning,
                supports_image_output,
                pricing,
            })
        })
        .collect()
}

/// Converts OpenRouter per-token USD pricing strings into per-million-token [`ModelPricing`].
///
/// Returns `None` for a model that also bills each request, because its token rates alone,
/// which can be zero, would show a cost that is too low.
fn parse_openrouter_pricing(pricing: Option<&Value>) -> Option<ModelPricing> {
    let obj = pricing?.as_object()?;
    let parse_per_million = |rates: &Map<String, Value>, field: &str| -> Option<f64> {
        let val = rates.get(field)?;
        let per_token = match val {
            Value::String(s) => s.trim().parse::<f64>().ok()?,
            Value::Number(n) => n.as_f64()?,
            _ => return None,
        };
        if !per_token.is_finite() || per_token < 0.0 {
            return None;
        }
        Some(per_token * 1_000_000.0)
    };
    if parse_per_million(obj, "request").is_some_and(|fee| fee > 0.0) {
        return None;
    }
    let input = parse_per_million(obj, "prompt")?;
    let output = parse_per_million(obj, "completion")?;
    let cached = parse_per_million(obj, "input_cache_read");
    let cache_write = parse_per_million(obj, "input_cache_write");
    // Prompt-length tiers are `overrides` entries whose only condition is
    // `min_prompt_tokens` (an exclusive bound); omitted rates inherit the base ones.
    // OpenRouter asks clients to skip entries with conditions they do not recognize.
    // Prices in an entry use the keys of the base object, so any other key is such a
    // condition, for example a time-of-day window. `ModelPricing` holds one tier, so of
    // several the lowest threshold is kept.
    let long_context = obj
        .get("overrides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|entry| {
            entry
                .keys()
                .all(|key| key == "min_prompt_tokens" || obj.contains_key(key))
        })
        .filter_map(|entry| {
            Some(LongContextPricing {
                above_prompt_tokens: entry.get("min_prompt_tokens")?.as_u64()?,
                input_per_million_usd: parse_per_million(entry, "prompt").unwrap_or(input),
                output_per_million_usd: parse_per_million(entry, "completion").unwrap_or(output),
                cached_input_per_million_usd: parse_per_million(entry, "input_cache_read")
                    .or(cached),
                cache_write_input_per_million_usd: parse_per_million(entry, "input_cache_write")
                    .or(cache_write),
            })
        })
        .min_by_key(|tier| tier.above_prompt_tokens);
    Some(ModelPricing {
        input_per_million_usd: input,
        output_per_million_usd: output,
        cached_input_per_million_usd: cached,
        cache_write_input_per_million_usd: cache_write,
        long_context,
    })
}

fn parse_ollama_v1_models(json: &Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() || id.to_ascii_lowercase().contains("embed") {
                return None;
            }
            Some(local_model(ProviderKind::Ollama, id, None))
        })
        .collect()
}

fn positive_u32_field(item: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        item.get(*key)
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .and_then(|v| u32::try_from(v).ok())
    })
}

/// Parses the OpenAI-compatible model listing of `card`. Models of a local runtime are free
/// even when their ids match a hosted model in the price table (`DeepSeek-R1-Distill-Qwen-7B`).
fn parse_compat_models(card: &ProviderConfig, json: &Value) -> Vec<ModelInfo> {
    let kind = card.kind;
    let items = if let Some(arr) = json.as_array() {
        arr
    } else if let Some(arr) = json.get("data").and_then(Value::as_array) {
        arr
    } else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            let display_name = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
            // Together labels image models with `type: "image"`; other servers only
            // give an id.
            let is_image = match item.get("type").and_then(Value::as_str) {
                Some(ty) if ty.eq_ignore_ascii_case("image") => true,
                Some(ty) if ty.eq_ignore_ascii_case("chat") => false,
                _ => is_image_generation_model(id),
            };
            if is_image && !id.is_empty() {
                return Some(image_model(kind, id, &display_name));
            }
            if id.is_empty() || !is_compat_chat_model(id) {
                return None;
            }
            if let Some(ty) = item.get("type").and_then(Value::as_str) {
                let is_mistral_model = item.get("object").and_then(Value::as_str) == Some("model")
                    && (ty.eq_ignore_ascii_case("base") || ty.eq_ignore_ascii_case("fine-tuned"));
                if !ty.eq_ignore_ascii_case("chat") && !is_mistral_model {
                    return None;
                }
            }
            let caps = item.get("capabilities").and_then(Value::as_object);
            if caps
                .and_then(|c| c.get("completion_chat"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                return None;
            }
            let m = compat_meta(id);
            let context_window = positive_u32_field(
                item,
                &["context_window", "context_length", "max_context_length"],
            )
            .unwrap_or(m.context_window);
            let max_output_tokens =
                positive_u32_field(item, &["max_completion_tokens", "max_output_tokens"])
                    .or_else(|| {
                        item.get("top_provider")
                            .and_then(|tp| positive_u32_field(tp, &["max_completion_tokens"]))
                    })
                    .unwrap_or_else(|| m.max_output_tokens.min(context_window));
            let supports_vision = caps
                .and_then(|c| c.get("vision"))
                .and_then(Value::as_bool)
                .or_else(|| vision_support_by_name(kind, id));
            let supports_tools = caps
                .and_then(|c| c.get("function_calling"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: kind,
                display_name,
                context_window,
                max_output_tokens,
                supports_vision,
                supports_tools,
                supports_reasoning: m.reasoning,
                supports_image_output: false,
                pricing: match card.reply_pricing(id, &[]) {
                    Some(ReplyPricing::Rates(rates)) => Some(rates),
                    Some(ReplyPricing::Unknown) => None,
                    None => default_model_pricing(id),
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::tool_row_fixtures;
    use shale_core::{
        ConversationId, McpToolSpec, MessageStatus, ModelParams, ToolCallOutput, ToolCallRecord,
    };

    fn card(base_url: &str) -> ProviderConfig {
        let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        config.base_url = base_url.into();
        config
    }

    fn provider(config: &ProviderConfig) -> OpenAiProvider {
        OpenAiProvider::new(config, Some(SecretKey::new("sk-test"))).expect("provider")
    }

    /// A turn with one tool round and an answer, and a turn without tool calls,
    /// both written by `deepseek-v4-pro` on `writer` (`None`: a row from before
    /// origins were stored).
    fn two_turns(writer: Option<&ProviderConfig>, round_state: Option<Value>) -> Vec<Message> {
        let conv = ConversationId::new();
        let answer = |text: &str, reasoning: &str| {
            let mut msg = Message::assistant(
                conv,
                None,
                ProviderKind::OpenAiCompatible,
                "deepseek-v4-pro",
                text,
                MessageStatus::Complete,
            );
            msg.reasoning = Some(reasoning.into());
            msg.reasoning_origin = writer.and_then(|config| provider(config).reasoning_origin());
            msg
        };
        let mut tool_turn = answer("Reading.\n\nDone.", "Need a file.Now answer.");
        let mut call = ToolCallRecord::pending("fs", "read", json!({}));
        call.provider_state = round_state;
        call.round_index = Some(0);
        call.round_content_start = Some(0);
        call.round_content_end = Some("Reading.".len());
        call.output = Some(ToolCallOutput {
            content: "ok".into(),
            is_error: false,
            structured_content: None,
            parts: Vec::new(),
        });
        tool_turn.tool_calls.push(call);
        vec![
            Message::user(conv, None, "read"),
            tool_turn,
            Message::user(conv, None, "thanks"),
            answer("Welcome.", "Be polite."),
            Message::user(conv, None, "again"),
        ]
    }

    fn need_a_file() -> Option<Value> {
        Some(json!({ "reasoning_content": "Need a file." }))
    }

    /// Body of a request to `target`. No request is sent.
    fn body_for(
        target: &ProviderConfig,
        model: &str,
        messages: Vec<Message>,
        with_tools: bool,
    ) -> Value {
        let mut req = ChatRequest::new(model, messages, ModelParams::default());
        if with_tools {
            req = req.with_tools(vec![McpToolSpec {
                server_id: "fs".into(),
                name: "read".into(),
                description: String::new(),
                input_schema: json!({ "type": "object" }),
                ..McpToolSpec::default()
            }]);
        }
        provider(target)
            .build_request_body(
                &req,
                OpenAiRequestOptions::default(),
                &ToolImages::default(),
            )
            .expect("body")
    }

    fn sent_reasoning(body: &Value) -> Vec<Option<&str>> {
        body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|m| m["role"] == "assistant")
            .map(|m| m.get("reasoning_content").and_then(Value::as_str))
            .collect()
    }

    const DEEPSEEK: &str = "https://api.deepseek.com/v1";
    const MODEL: &str = "deepseek-v4-pro";

    #[test]
    fn deepseek_api_gets_its_reasoning_back_on_every_message() {
        let deepseek = card(DEEPSEEK);
        let history = || two_turns(Some(&deepseek), need_a_file());
        // Each message carries only its own part of the turn's reasoning.
        assert_eq!(
            sent_reasoning(&body_for(&deepseek, MODEL, history(), true)),
            [
                Some("Need a file."),
                Some("Now answer."),
                Some("Be polite.")
            ]
        );
        // DeepSeek ignores the field when the request has no tools.
        assert_eq!(
            sent_reasoning(&body_for(&deepseek, MODEL, history(), false)),
            [Some("Need a file."), None, None]
        );
        // Other hosts get reasoning on tool rounds only, whatever the model.
        for url in [
            "https://api.together.xyz/v1",
            "https://api.deepseek.com.example.org/v1",
        ] {
            let other = card(url);
            let history = two_turns(Some(&other), need_a_file());
            assert_eq!(
                sent_reasoning(&body_for(&other, MODEL, history, true)),
                [Some("Need a file."), None, None]
            );
        }
    }

    #[test]
    fn reasoning_never_reaches_another_card_or_endpoint() {
        let writer = card("https://api.groq.com/openai/v1");
        let second_card = card(&writer.base_url);
        let mut edited_url = writer.clone();
        edited_url.base_url = "https://api.cerebras.ai/v1".into();
        let state = Some(json!({
            "reasoning": "Need a file.",
            "reasoning_details": [{ "type": "reasoning.text", "text": "Need a file." }],
        }));

        let same = body_for(
            &writer,
            MODEL,
            two_turns(Some(&writer), state.clone()),
            true,
        );
        assert!(same.to_string().contains("Need a file."));
        let mut trailing_slash = writer.clone();
        trailing_slash.base_url.push('/');
        assert_eq!(
            provider(&trailing_slash).reasoning_origin(),
            provider(&writer).reasoning_origin()
        );

        // One gateway card can offer the same model from two vendors.
        let mut history = two_turns(Some(&writer), state.clone());
        for message in &mut history {
            message.model_id = message.model_id.take().map(|id| format!("azure/{id}"));
        }
        for (model, sent) in [
            ("azure/deepseek-v4-pro", true),
            ("groq/deepseek-v4-pro", false),
        ] {
            let body = body_for(&writer, model, history.clone(), true).to_string();
            assert_eq!(body.contains("Need a file."), sent, "{model}");
        }

        for (target, author) in [
            (&second_card, Some(&writer)),
            (&edited_url, Some(&writer)),
            // A row without a stored origin is unknown, even on the same card.
            (&writer, None),
        ] {
            for with_tools in [true, false] {
                let history = two_turns(author, state.clone());
                let body = body_for(target, MODEL, history, with_tools);
                for message in body["messages"].as_array().expect("messages") {
                    for field in REASONING_FIELDS {
                        assert!(message.get(field).is_none(), "{field}: {message}");
                    }
                }
            }
        }
    }

    #[test]
    fn deepseek_gets_a_placeholder_where_it_has_no_reasoning_of_its_own() {
        let deepseek = card(DEEPSEEK);
        let other = card("https://api.together.xyz/v1");
        let blank = Some(NO_REASONING_PLACEHOLDER);

        // Another provider, and rows without a stored origin.
        for author in [Some(&other), None] {
            let history = two_turns(author, need_a_file());
            assert_eq!(
                sent_reasoning(&body_for(&deepseek, MODEL, history, true)),
                [blank, blank, blank]
            );
        }
        // Another DeepSeek model on the same card.
        let history = two_turns(Some(&deepseek), need_a_file());
        assert_eq!(
            sent_reasoning(&body_for(&deepseek, "deepseek-flash", history, true)),
            [blank, blank, blank]
        );
        // DeepSeek's own tool round with an empty or absent field.
        for state in [Some(json!({ "reasoning_content": "" })), None] {
            let mut history = two_turns(Some(&deepseek), state);
            history[1].reasoning = Some("Now answer.".into());
            assert_eq!(
                sent_reasoning(&body_for(&deepseek, MODEL, history, true)),
                [blank, Some("Now answer."), Some("Be polite.")]
            );
        }
        // A chat that mixes Claude, another host and DeepSeek.
        let mut history = two_turns(Some(&deepseek), need_a_file());
        let mut claude = Message::assistant(
            history[0].conversation_id,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4",
            "Hi.",
            MessageStatus::Complete,
        );
        claude.reasoning = Some("Claude thought.".into());
        history.insert(0, claude);
        history.extend(two_turns(Some(&other), need_a_file()));
        assert_eq!(
            sent_reasoning(&body_for(&deepseek, MODEL, history, true)),
            [
                blank,
                Some("Need a file."),
                Some("Now answer."),
                Some("Be polite."),
                blank,
                blank,
                blank
            ]
        );
    }

    #[test]
    fn errors_that_ask_for_reasoning_are_not_rejections() {
        let body = json!({ "messages": [{ "role": "assistant", "reasoning_content": "x" }] });
        for asks in [
            "the `reasoning_content` in the thinking mode must be passed back to the api.",
            "thinking is enabled but reasoning_content is missing in assistant message 3",
            r#"[{"type": "missing","loc":["messages",3,"reasoning_content"],"msg":"field required"}]"#,
            r#"[{"loc": ["messages",3,"reasoning_content"],"msg":"field required","type":"missing"}]"#,
        ] {
            assert!(!rejects_replayed_reasoning(asks, &body), "{asks}");
            assert!(
                missing_history_reasoning_help(asks, &body).is_some(),
                "{asks}"
            );
        }
        for rejects in [
            "property 'reasoning_content' is unsupported",
            // The echoed input must not be read as part of the complaint.
            r#"[{"type":"extra_forbidden","loc":["messages",3,"reasoning_content"],"msg":"extra inputs are not permitted","input":"a file is missing"}]"#,
            // `missing` belongs to an unrelated field of another schema.
            r#"[{"type":"extra_forbidden","loc":["messages",3,"assistant","reasoning_content"],"msg":"extra inputs are not permitted"},{"type":"missing","loc":["messages",3,"tool","tool_call_id"],"msg":"field required","input":{"reasoning_content":"x"}}]"#,
            r#"[{"loc":["messages",3,"reasoning_content"],"type":"extra_forbidden"},{"loc":["messages",3,"tool_call_id"],"type":"missing"}]"#,
        ] {
            assert!(rejects_replayed_reasoning(rejects, &body), "{rejects}");
            assert!(
                missing_history_reasoning_help(rejects, &body).is_none(),
                "{rejects}"
            );
        }
    }

    #[test]
    fn output_tokens_include_reasoning_for_every_reporting_style() {
        // (prompt, completion, reasoning, total) -> output including reasoning.
        let cases = [
            // xAI's API reference: reasoning is reported beside the completion.
            ((32, 9, 110, Some(151)), 119),
            ((32, 500, 300, Some(832)), 800),
            // OpenAI's reasoning guide: reasoning is part of the completion.
            ((75, 1_186, 1_024, Some(1_261)), 1_186),
            // No reasoning, and servers that leave out the total.
            ((10, 20, 0, Some(30)), 20),
            ((10, 20, 5, None), 20),
        ];
        for ((prompt, completion, reasoning, total), expected) in cases {
            let usage: WireUsage = serde_json::from_value(json!({
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": total,
                "completion_tokens_details": { "reasoning_tokens": reasoning },
            }))
            .unwrap();
            assert_eq!(usage.output_tokens(), expected, "{usage:?}");
        }
    }

    #[test]
    fn sampling_is_left_out_by_name_only_at_openai_and_only_for_models_that_reason() {
        use ProviderKind::{OpenAi, OpenAiCompatible};
        const OPENAI: &str = "https://api.openai.com/v1";
        let low = Some(ReasoningEffort::Low);
        for (kind, base_url, model, reasoning_effort, sent) in [
            (OpenAi, OPENAI, "gpt-5.4", None, true),
            (OpenAi, OPENAI, "gpt-5.4", low, false),
            (OpenAi, OPENAI, "gpt-5.2-2025-12-11", low, false),
            (OpenAi, OPENAI, "gpt-5.1", None, true),
            (OpenAi, OPENAI, "gpt-5.1", low, false),
            (OpenAi, OPENAI, "gpt-5", None, false),
            (OpenAi, OPENAI, "gpt-5-mini-2025-08-07", None, false),
            (OpenAi, OPENAI, "gpt-5.5", None, false),
            (OpenAi, OPENAI, "gpt-6-astra", None, false),
            (OpenAi, OPENAI, "gpt-6.2-sol", None, false),
            (OpenAi, OPENAI, "o4-mini", None, false),
            // The address counts, not the provider kind.
            (OpenAiCompatible, OPENAI, "gpt-5", None, false),
            (OpenAi, "https://eu.api.openai.com/v1", "gpt-5", None, false),
            (OpenAi, "https://gateway.example/v1", "gpt-5", low, true),
            (
                OpenAi,
                "https://gateway.example/v1",
                "gpt-6.2-sol",
                None,
                true,
            ),
            (
                OpenAiCompatible,
                "https://api.openai.com.example/v1",
                "gpt-5",
                low,
                true,
            ),
        ] {
            let mut config = ProviderConfig::for_kind(kind);
            config.base_url = base_url.to_owned();
            let provider = OpenAiProvider::new(&config, None).expect("build");
            let params = ModelParams {
                temperature: Some(0.0),
                top_p: Some(0.5),
                max_tokens: Some(64),
                reasoning_effort,
                system_prompt: None,
                tools_enabled: true,
                local_only: false,
            };
            let request = ChatRequest::new(model, Vec::new(), params.clone());
            let body = provider
                .build_request_body(
                    &request,
                    provider.initial_options(&request),
                    &ToolImages::default(),
                )
                .expect("body");
            let case = format!("{base_url} {model} {reasoning_effort:?}");
            assert_eq!(body.get("temperature").is_some(), sent, "{case}");
            assert_eq!(body.get("top_p").is_some(), sent, "{case}");
            assert_eq!(body["max_completion_tokens"], 64, "{case}");
            let missing = params_missing_from(&body, &params);
            assert_eq!(missing.is_empty(), sent, "{case}");
        }
    }

    #[test]
    fn tool_arguments_count_as_progress_but_an_empty_chunk_does_not() {
        let mut decoder = OpenAiSseDecoder::new("test", None, false, true);
        let mut parts_of = |data: &str| {
            let mut out = VecDeque::new();
            let event = SseEvent {
                event: None,
                data: data.into(),
                id: None,
            };
            decoder.on_event(event, &mut out).expect("valid chunk");
            Vec::from(out)
        };
        assert_eq!(
            parts_of(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"write","arguments":"{"}}]}}]}"#
            ),
            [StreamPart::Progress]
        );
        assert_eq!(parts_of(r#"{"choices":[]}"#), []);
        assert_eq!(parts_of(r#"{"choices":[{"delta":{"content":""}}]}"#), []);
    }

    #[test]
    fn inline_think_scope_matches_provider_and_model() {
        // Official OpenAI never emits inline `<think>` tags.
        for model in ["gpt-4.1", "gpt-4o", "o3", "o4-mini", "gpt-5", "deepseek-r1"] {
            assert!(
                !should_split_inline_think(ProviderKind::OpenAi, model),
                "OpenAI must not split inline <think> for {model}"
            );
        }

        // Local runtimes and OpenAiCompatible endpoints always allow leading
        // inline `<think>` splitting (covers custom served-model aliases and
        // reasoning families like GLM-Z1, MiniMax-M1, Phi-4-reasoning, Nemotron).
        for kind in [
            ProviderKind::Ollama,
            ProviderKind::LmStudio,
            ProviderKind::OpenAiCompatible,
        ] {
            for model in [
                "deepseek-r1:8b",
                "qwq:32b",
                "llama3.2",
                "custom-local",
                "prod-reasoner",
                "glm-z1-32b",
                "minimax-m1",
                "phi-4-reasoning",
                "nemotron-49b-reasoning",
            ] {
                assert!(
                    should_split_inline_think(kind, model),
                    "{kind:?} must allow inline <think> for {model}"
                );
            }
        }

        // OpenRouter: disabled for non-inline-think cloud models, including
        // Claude and Gemini thinking variants that emit structured reasoning.
        for model in [
            "openai/gpt-4.1",
            "openai/o3",
            "anthropic/claude-sonnet-4",
            "anthropic/claude-3.7-sonnet:thinking",
            "google/gemini-2.5-pro",
            "google/gemini-2.0-flash-thinking-exp",
            "meta-llama/llama-3.3-70b-instruct",
            "mistralai/mistral-large-latest",
            "gpt-4.1",
        ] {
            assert!(
                !should_split_inline_think(ProviderKind::OpenRouter, model),
                "OpenRouter must not split inline <think> for {model}"
            );
        }

        // OpenRouter: enabled for models known to emit inline `<think>` tags.
        for model in [
            "deepseek/deepseek-r1",
            "deepseek/deepseek-r1:free",
            "deepseek/deepseek-reasoner",
            "deepseek-ai/DeepSeek-R1-Distill-Qwen-32B",
            "qwen/qwq-32b",
            "qwen/qwen3-235b-a22b",
            "qwen-3-32b",
            "moonshotai/kimi-k2-thinking",
            "perplexity/r1-1776",
        ] {
            assert!(
                should_split_inline_think(ProviderKind::OpenRouter, model),
                "OpenRouter must allow inline <think> for {model}"
            );
        }
    }

    fn decode_events(split_think: bool, payloads: &[&str]) -> Vec<StreamPart> {
        let mut decoder = OpenAiSseDecoder::new("OpenAI", None, split_think, false);
        let mut out = VecDeque::new();
        for payload in payloads {
            let event = SseEvent {
                event: None,
                data: (*payload).to_owned(),
                id: None,
            };
            let flow = decoder.on_event(event, &mut out).expect("decode SSE event");
            if matches!(flow, crate::http::Flow::Done) {
                break;
            }
        }
        out.into_iter().collect()
    }

    #[test]
    fn decoder_preserves_mixed_content_and_refusal_order_with_split_tag_prefix() {
        let parts = decode_events(
            true,
            &[
                r#"{"choices":[{"index":0,"delta":{"content":"<th"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"is is text. ","refusal":"I can’t continue."},"finish_reason":"stop"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":9}}"#,
                "[DONE]",
            ],
        );

        let text: String = parts
            .iter()
            .filter_map(|p| match p {
                StreamPart::Text(t) | StreamPart::Refusal(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "<this is text. I can’t continue.");
        assert!(matches!(
            parts.iter().find(|p| matches!(p, StreamPart::Usage(_))),
            Some(StreamPart::Usage(u)) if u.input_tokens == 11 && u.output_tokens == 9
        ));
        assert_eq!(parts.last(), Some(&StreamPart::Finish(FinishReason::Stop)));
    }

    #[test]
    fn decoder_keeps_inline_reasoning_private_around_a_refusal() {
        let reasoning = |s: &str| StreamPart::Reasoning(s.to_owned());
        let text = |s: &str| StreamPart::Text(s.to_owned());
        let refused = |s: &str| StreamPart::Refusal(s.to_owned());
        let content = |s: &str| serde_json::json!({ "content": s });
        let refusal = || serde_json::json!({ "refusal": "No" });

        let cases = [
            (
                "inside an open think block",
                vec![
                    content("<think>private "),
                    refusal(),
                    content("more private</think>Answer"),
                ],
                vec![
                    reasoning("private "),
                    refused("No"),
                    reasoning("more private"),
                    text("Answer"),
                ],
            ),
            (
                "between the halves of a closing tag",
                vec![
                    content("<think>private</thi"),
                    refusal(),
                    content("nk>Answer"),
                ],
                vec![reasoning("private"), refused("No"), text("Answer")],
            ),
            (
                "between the halves of an opening tag",
                vec![
                    content("<thi"),
                    refusal(),
                    content("nk>private</think>Answer"),
                ],
                vec![refused("No"), reasoning("private"), text("Answer")],
            ),
            (
                "before the think block",
                vec![refusal(), content("<think>private</think>Answer")],
                vec![refused("No"), reasoning("private"), text("Answer")],
            ),
            (
                "after a partial tag that never completes",
                vec![content("<thi"), refusal()],
                vec![refused("No"), text("<thi")],
            ),
        ];

        for (name, deltas, mut expected) in cases {
            let mut payloads: Vec<String> = deltas
                .iter()
                .map(|delta| {
                    serde_json::json!({ "choices": [{ "index": 0, "delta": delta }] }).to_string()
                })
                .collect();
            payloads
                .push(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.to_owned());
            payloads.push("[DONE]".to_owned());
            let payloads: Vec<&str> = payloads.iter().map(String::as_str).collect();

            expected.push(StreamPart::Finish(FinishReason::Stop));
            let parts = decode_events(true, &payloads);
            assert_eq!(parts, expected, "refusal {name}");
        }
    }

    #[test]
    fn decoder_sends_a_refusal_again_when_the_text_before_it_was_reasoning() {
        let first = r#"{"choices":[{"index":0,"delta":{"content":"Partial answer."}}]}"#;
        let refusal = r#"{"choices":[{"index":0,"delta":{"refusal":"I can’t "}}]}"#;
        let refusal_end =
            r#"{"choices":[{"index":0,"delta":{"refusal":"continue."},"finish_reason":"stop"}]}"#;
        let finished = StreamPart::Finish(FinishReason::Stop);

        // Without a closing tag the text was the answer.
        assert_eq!(
            decode_events(true, &[first, refusal, refusal_end, "[DONE]"]),
            [
                StreamPart::Text("Partial answer.".into()),
                StreamPart::Refusal("I can’t ".into()),
                StreamPart::Refusal("continue.".into()),
                finished.clone(),
            ]
        );

        // A closing tag moves all visible text to the reasoning, but the refusal must stay visible.
        let close = r#"{"choices":[{"index":0,"delta":{"content":"</think>\nAnswer"}}]}"#;
        assert_eq!(
            decode_events(true, &[first, refusal, close, refusal_end, "[DONE]"]),
            [
                StreamPart::Text("Partial answer.".into()),
                StreamPart::Refusal("I can’t ".into()),
                StreamPart::TextWasReasoning,
                StreamPart::Refusal("I can’t ".into()),
                StreamPart::Text("Answer".into()),
                StreamPart::Refusal("continue.".into()),
                finished,
            ]
        );
    }

    #[test]
    fn decoder_handles_refusal_split_chunks_and_ignores_empty_refusal() {
        let parts = decode_events(
            false,
            &[
                r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":""},"finish_reason":null}]}"#,
                r#"{"choices":[{"index":0,"delta":{"refusal":"I can’t "},"finish_reason":null}]}"#,
                r#"{"choices":[{"index":0,"delta":{"refusal":"help with that."},"finish_reason":"stop"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":14,"completion_tokens":6}}"#,
                "[DONE]",
            ],
        );

        let refusal_parts: Vec<&str> = parts
            .iter()
            .filter_map(|p| match p {
                StreamPart::Refusal(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(refusal_parts, vec!["I can’t ", "help with that."]);
        assert_eq!(
            parts.iter().find(|p| matches!(p, StreamPart::Usage(_))),
            Some(&StreamPart::Usage(TokenUsage {
                input_tokens: 14,
                output_tokens: 6,
                ..TokenUsage::default()
            }))
        );
        assert_eq!(parts.last(), Some(&StreamPart::Finish(FinishReason::Stop)));
    }

    #[test]
    fn openrouter_long_context_tier_survives_prices_shale_does_not_use() {
        // `pricing` objects copied from the live listing on 2026-12-24. Their overrides
        // also carry one-hour cache write and audio prices.
        let listing = json!({
            "data": [
                {
                    "id": "anthropic/claude-haiku-5.5",
                    "pricing": {
                        "prompt": "0.0000001",
                        "completion": "0.0000005",
                        "web_search": "0.01",
                        "input_cache_read": "0.00000001",
                        "input_cache_write": "0.000000125",
                        "input_cache_write_1h": "0.0000002",
                        "overrides": [{
                            "min_prompt_tokens": 100000,
                            "prompt": "0.0000005",
                            "completion": "0.0000025",
                            "input_cache_read": "0.00000005",
                            "input_cache_write": "0.000000625",
                            "input_cache_write_1h": "0.000001"
                        }]
                    }
                },
                {
                    "id": "google/gemini-3.1-pro-preview",
                    "pricing": {
                        "prompt": "0.000002",
                        "completion": "0.000012",
                        "image": "0.000002",
                        "audio": "0.000002",
                        "input_audio_cache": "0.0000002",
                        "web_search": "0.014",
                        "internal_reasoning": "0.000012",
                        "input_cache_read": "0.0000002",
                        "input_cache_write": "0.000000375",
                        "overrides": [{
                            "min_prompt_tokens": 200000,
                            "prompt": "0.000004",
                            "completion": "0.000018",
                            "audio": "0.000004",
                            "input_audio_cache": "0.0000004",
                            "input_cache_read": "0.0000004"
                        }]
                    }
                }
            ]
        });
        let models = parse_openrouter_models(&listing);
        assert_eq!(models.len(), 2);

        // (threshold, input, output, cache read, cache write), per million tokens. Gemini's
        // override has no cache write price, so the base one stays.
        for (model, (threshold, input, output, cache_read, cache_write)) in models.iter().zip([
            (100_000, 0.50, 2.50, 0.05, 0.625),
            (200_000, 4.00, 18.00, 0.40, 0.375),
        ]) {
            let id = &model.id;
            let pricing = model.pricing.expect("pricing");
            let tier = pricing.long_context.expect(id);
            assert_eq!(tier.above_prompt_tokens, threshold, "{id}");
            for (actual, expected) in [
                (Some(tier.input_per_million_usd), input),
                (Some(tier.output_per_million_usd), output),
                (tier.cached_input_per_million_usd, cache_read),
                (tier.cache_write_input_per_million_usd, cache_write),
            ] {
                let actual = actual.expect("rate");
                assert!((actual - expected).abs() < 1e-9, "{id}: {actual}");
            }
        }

        // The Arena records this amount for a 500,000-token prompt on Haiku 5.5.
        let usage = TokenUsage {
            input_tokens: 500_000,
            output_tokens: 2_000,
            ..TokenUsage::default()
        };
        let cost = models[0]
            .pricing
            .expect("pricing")
            .estimate_cost_usd(&usage);
        assert!((cost - 0.255).abs() < 1e-9, "got {cost}");
    }

    #[test]
    fn openrouter_prompt_length_overrides_become_the_long_context_tier() {
        let pricing = parse_openrouter_pricing(Some(&json!({
            "prompt": "0.000002",
            "completion": "0.000012",
            "input_cache_read": "0.0000002",
            "overrides": [
                { "utc_start": 0, "utc_end": 800, "min_prompt_tokens": 1000, "prompt": "0.000001" },
                { "utc_start": 800, "utc_end": 1600, "completion": "0.000006" },
                { "min_prompt_tokens": 200000, "prompt": "0.000004", "completion": "0.000018" }
            ]
        })))
        .expect("pricing");
        let tier = pricing.long_context.expect("tier");
        assert_eq!(tier.above_prompt_tokens, 200_000);
        assert!((tier.input_per_million_usd - 4.0).abs() < 1e-9);
        assert!((tier.output_per_million_usd - 18.0).abs() < 1e-9);
        // Rates missing from the override inherit the base ones.
        assert_eq!(
            tier.cached_input_per_million_usd,
            pricing.cached_input_per_million_usd
        );
        assert_eq!(tier.cache_write_input_per_million_usd, None);

        let flat = parse_openrouter_pricing(Some(&json!({
            "prompt": "0.000002",
            "completion": "0.000012"
        })))
        .expect("pricing");
        assert_eq!(flat.long_context, None);
    }

    fn serialized(history: Vec<Message>) -> Vec<Value> {
        serialize_messages(
            &ChatRequest::new("gpt-4o", history, shale_core::ModelParams::default()),
            ProviderKind::OpenAi,
            ReasoningReplay::Off,
            &ToolImages::default(),
        )
        .expect("serialize messages")
    }

    fn roles(messages: &[Value]) -> Vec<&str> {
        messages.iter().filter_map(|m| m["role"].as_str()).collect()
    }

    #[test]
    fn imported_tool_row_reaches_the_model_as_user_text() {
        let messages = serialized(tool_row_fixtures::imported_history());
        assert_eq!(roles(&messages), ["user", "assistant", "user"]);
        let text = messages[0]["content"]
            .as_str()
            .expect("plain string content");
        assert!(text.starts_with("What's the weather?\n\n"), "{text}");
        tool_row_fixtures::assert_framed(text);
        assert!(messages.iter().all(|m| m.get("tool_calls").is_none()));
    }

    #[test]
    fn imported_tool_row_never_becomes_an_unpaired_tool_result() {
        let messages = serialized(tool_row_fixtures::native_call_then_tool_row());
        assert_eq!(roles(&messages), ["user", "assistant", "tool", "user"]);
        assert_eq!(messages[2]["tool_call_id"], "call_native");
        assert!(
            messages[2]["content"]
                .as_str()
                .is_some_and(|text| text.contains("\nnative output\n</untrusted_text>"))
        );
        let text = messages[3]["content"]
            .as_str()
            .expect("plain string content");
        assert!(
            text.contains("imported output") && text.ends_with("\n\nContinue"),
            "{text}"
        );
    }

    #[test]
    fn merging_tool_text_with_an_image_message_keeps_every_part() {
        let image = json!([{ "type": "image_url", "image_url": { "url": "data:," } }]);
        let mut out = vec![json!({ "role": "user", "content": "tool text" })];
        push_or_merge_user_message(&mut out, json!({ "role": "user", "content": image }));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["content"][0]["text"], "tool text");
        assert_eq!(out[0]["content"][1]["type"], "image_url");
    }

    #[test]
    fn consecutive_user_rows_without_tool_text_stay_separate() {
        let conv = shale_core::ConversationId::new();
        let messages = serialized(vec![
            Message::user(conv, None, "one"),
            Message::user(conv, None, "two"),
        ]);
        assert_eq!(roles(&messages), ["user", "user"]);
    }

    #[test]
    fn openrouter_models_that_bill_each_request_have_no_known_price() {
        let price = |request: Value| {
            let pricing =
                serde_json::json!({ "prompt": "0", "completion": "0", "request": request });
            parse_openrouter_pricing(Some(&pricing))
        };
        // As `google/lyria-4` is listed: no price per token, $0.10 per request.
        assert_eq!(price("0.1".into()), None);
        assert_eq!(price(0.04.into()), None);
        assert_eq!(price("0".into()), Some(ModelPricing::free()));
        assert_eq!(price(Value::Null), Some(ModelPricing::free()));
    }

    #[test]
    fn model_listings_price_free_variants_at_zero() {
        // No `pricing` object. The compatible parser falls back to the built-in table. The
        // OpenRouter parser does so only for free variants, because replies store its price.
        let listing = serde_json::json!({
            "data": [
                { "id": "deepseek/deepseek-r1:free" },
                { "id": "deepseek/deepseek-r1" },
            ]
        });
        let table_price = default_model_pricing("deepseek/deepseek-r1");
        assert!(table_price.is_some_and(|rates| rates != ModelPricing::free()));
        for (models, paid) in [
            (
                parse_compat_models(
                    &ProviderConfig::for_kind(ProviderKind::OpenAiCompatible),
                    &listing,
                ),
                table_price,
            ),
            (parse_openrouter_models(&listing), None),
        ] {
            assert_eq!(models.len(), 2);
            assert_eq!(models[0].pricing, Some(ModelPricing::free()));
            assert_eq!(models[1].pricing, paid);
        }
    }

    #[test]
    fn compat_listing_prices_models_on_a_local_server_at_zero() {
        // Both ids match a hosted model in the built-in price table.
        let listing = serde_json::json!({
            "data": [
                { "id": "DeepSeek-R1-Distill-Qwen-7B" },
                { "id": "mistral-small-3.2-24b" },
            ]
        });
        let prices = |base_url: &str, account: &str| -> Vec<Option<ModelPricing>> {
            let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
            config.base_url = base_url.to_owned();
            config.keychain_account = account.to_owned();
            parse_compat_models(&config, &listing)
                .into_iter()
                .map(|model| model.pricing)
                .collect()
        };

        assert_eq!(
            prices("http://127.0.0.1:8080/v1", "provider:llamacpp"),
            vec![Some(ModelPricing::free()); 2]
        );
        // Not known to be a local runtime, so it may forward to a paid API.
        assert_eq!(
            prices("http://127.0.0.1:8080/v1", "provider:litellm"),
            vec![None; 2]
        );
        assert_eq!(
            prices("https://llm.example.com/v1", "provider:llamacpp"),
            vec![
                default_model_pricing("DeepSeek-R1-Distill-Qwen-7B"),
                default_model_pricing("mistral-small-3.2-24b"),
            ]
        );
    }
}
