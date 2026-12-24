//! OpenAI and OpenAI-compatible provider client.
//!
//! Supports `OpenAi`, `OpenRouter`, `OpenAiCompatible`, `Ollama` (with `/v1`
//! path normalization and `/api/tags` model discovery), and `LmStudio`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use shale_core::provider::{
    ModelInfo, ModelParams, ModelPricing, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey,
    TokenUsage, default_model_pricing,
};
use shale_core::tree::{Message, Role};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::catalog::{
    compat_meta, emits_inline_think, is_compat_chat_model, is_openai_chat_model,
    is_openai_reasoning_model, local_model, openai_meta, uses_implicit_open_think,
};
use crate::convert::{
    MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, assistant_has_payload,
    assistant_replay_rounds, attachment_text, bare_model, call_id, inline_image,
    next_synthetic_call_id, object_schema, parse_tool_arguments, system_text, tool_result,
};
use crate::error::{ProviderError, redact};
use crate::http::{
    BaseUrl, DEFAULT_IDLE_TIMEOUT, HardenedClient, HttpClientPool, ReqCtx, SseDecoder,
    build_provider_clients, byte_stream, drive_sse, get_json, join_url, send_request,
    sensitive_header, validate_base_url,
};
use crate::local_detect::{parse_lm_studio_models, parse_ollama_tags};
use crate::sse::{SseEvent, ThinkSegment, ThinkTagSplitter};
use crate::traits::{
    ChatRequest, FinishReason, LlmProvider, PartStream, StreamPart, finish_reason_for_turn,
};

/// Client for OpenAI, OpenRouter, Ollama, LM Studio, and custom OpenAI-compatible servers.
pub struct OpenAiProvider {
    kind: ProviderKind,
    base_url: BaseUrl,
    api_key: Option<SecretKey>,
    stream_client: HardenedClient,
    meta_client: HardenedClient,
    idle_timeout: Duration,
    /// Request options that this endpoint accepted after it rejected others,
    /// so that only the first message pays for the extra round trips. The effort
    /// is part of the key because some models accept `temperature` only without
    /// reasoning.
    accepted_options: Mutex<HashMap<(String, Option<ReasoningEffort>), OpenAiRequestOptions>>,
    ignored_params: Mutex<IgnoredParams>,
}

/// Parameters that the user set but that accepted requests left out.
#[derive(Default)]
struct IgnoredParams {
    /// From the latest accepted request of each model and reasoning effort.
    latest: HashMap<(String, Option<ReasoningEffort>), Vec<&'static str>>,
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
            base_url,
            api_key,
            stream_client,
            meta_client,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            accepted_options: Mutex::default(),
            ignored_params: Mutex::default(),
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
            .get(&(req.model.clone(), req.params.reasoning_effort))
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
    ) -> Result<Value, ProviderError> {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(req.model.clone()));
        body.insert("stream".into(), Value::Bool(true));
        if opts.include_stream_options {
            body.insert("stream_options".into(), json!({ "include_usage": true }));
        }

        let messages = serialize_messages(req)?;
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
            && opts.include_reasoning_effort
            && let Some(effort) = req.params.reasoning_effort
        {
            body.insert("reasoning_effort".into(), Value::String(effort.to_string()));
        }

        if !req.tools.is_empty() {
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
    include_reasoning_effort: bool,
    include_temperature: bool,
    include_top_p: bool,
}

impl Default for OpenAiRequestOptions {
    fn default() -> Self {
        Self {
            token_cap: TokenCap::MaxTokens,
            include_stream_options: true,
            include_reasoning_effort: true,
            include_temperature: true,
            include_top_p: true,
        }
    }
}

fn serialize_messages(req: &ChatRequest) -> Result<Vec<Value>, ProviderError> {
    let mut out = Vec::new();
    if let Some(sys) = system_text(&req.params, &req.messages) {
        out.push(json!({ "role": "system", "content": sys }));
    }

    for msg in &req.messages {
        match msg.role {
            Role::System | Role::Tool => {}
            Role::User => {
                out.push(serialize_user_message(msg)?);
            }
            Role::Assistant => {
                if !assistant_has_payload(msg) {
                    continue;
                }
                for round in assistant_replay_rounds(msg) {
                    if round.tool_calls.is_empty() {
                        if !round.text.trim().is_empty() {
                            out.push(json!({
                                "role": "assistant",
                                "content": round.text,
                            }));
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
                        out.push(json!({
                            "role": "assistant",
                            "content": content_val,
                            "tool_calls": calls,
                        }));
                        for tc in round.tool_calls {
                            let (result_text, _is_err) = tool_result(tc);
                            out.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id(tc),
                                "content": result_text,
                            }));
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn serialize_user_message(msg: &Message) -> Result<Value, ProviderError> {
    let mut images = Vec::new();
    for att in &msg.attachments {
        if let Some(img) = inline_image(att)? {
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
        parts.push(json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{};base64,{}", img.mime_type, img.data_base64),
            }
        }));
    }
    Ok(json!({ "role": "user", "content": parts }))
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.require_key_if_needed(true)?;
        let headers = self.build_headers(false)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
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
            ProviderKind::OpenRouter => parse_openrouter_models(&json),
            ProviderKind::LmStudio => parse_lm_studio_models(&json),
            ProviderKind::Ollama => parse_ollama_v1_models(&json),
            _ => parse_compat_models(self.kind, &json),
        };
        Ok(models)
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<PartStream, ProviderError> {
        self.require_key_if_needed(false)?;
        let url = join_url(&self.api_base(), "chat/completions");
        let headers = self.build_headers(true)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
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
        let resp = loop {
            let body = self.build_request_body(&req, opts)?;
            let sent_stream_options = body.get("stream_options").is_some();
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
                Some(req.response_header_timeout),
            )
            .await
            {
                Ok(r) => break r,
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
                    if sent_reasoning_effort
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
                    if changed {
                        tracing::debug!(
                            provider = self.label(),
                            status,
                            include_stream_options = opts.include_stream_options,
                            include_reasoning_effort = opts.include_reasoning_effort,
                            include_temperature = opts.include_temperature,
                            include_top_p = opts.include_top_p,
                            token_cap = opts.token_cap.name(),
                            "retrying OpenAI-compatible request without unsupported parameters"
                        );
                        continue;
                    }
                    return Err(ProviderError::Http {
                        status,
                        message: message.clone(),
                    });
                }
                Err(e) => return Err(e),
            }
        };

        if lasting != initial {
            self.accepted_options
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert((req.model.clone(), req.params.reasoning_effort), lasting);
        }
        self.ignored_params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .latest
            .insert(
                (req.model.clone(), req.params.reasoning_effort),
                ignored_params,
            );

        let bytes = byte_stream(resp, self.label(), self.api_key.clone());
        // A level that the server rejected above says nothing about this response.
        let reasoning_requested =
            opts.include_reasoning_effort && req.params.reasoning_effort.is_some();
        let think = inline_think_splitter(self.kind, &req.model, reasoning_requested);
        let decoder = OpenAiSseDecoder::new(self.label(), self.api_key.clone(), think);
        Ok(drive_sse(
            bytes,
            decoder,
            cancel,
            self.idle_timeout,
            self.label(),
        ))
    }

    fn take_ignored_params(&self, model: &str, params: &ModelParams) -> Vec<&'static str> {
        let mut state = self
            .ignored_params
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let IgnoredParams { latest, reported } = &mut *state;
        let Some(ignored) = latest.get(&(model.to_owned(), params.reasoning_effort)) else {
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

    async fn health_check(&self) -> Result<bool, ProviderError> {
        match self.list_models().await {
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
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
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

struct PendingToolCall {
    id: String,
    name: String,
    args: String,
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

    fn drain_into(&mut self, out: &mut VecDeque<StreamPart>, truncated: bool) -> bool {
        let mut emitted = false;
        for call in self.calls.drain(..) {
            if call.name.is_empty() && call.args.is_empty() {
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
                provider_state: None,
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

/// Selects the inline `<think>` splitter for one response, if any.
///
/// Accepting a `</think>` without its opening tag means holding back the start
/// of the response, so an answer without reasoning would not stream.
/// [`uses_implicit_open_think`] limits that to responses expected to contain
/// reasoning. `reasoning_requested` must be `true` only if the server accepted a
/// reasoning level. `OpenRouter` is exempt because it returns reasoning in a
/// separate field.
fn inline_think_splitter(
    kind: ProviderKind,
    model: &str,
    reasoning_requested: bool,
) -> Option<ThinkTagSplitter> {
    if !should_split_inline_think(kind, model) {
        return None;
    }
    let may_omit_open_tag =
        kind != ProviderKind::OpenRouter && uses_implicit_open_think(model, reasoning_requested);
    Some(if may_omit_open_tag {
        ThinkTagSplitter::with_implicit_open()
    } else {
        ThinkTagSplitter::new()
    })
}

struct OpenAiSseDecoder {
    label: &'static str,
    secret: Option<SecretKey>,
    think: Option<ThinkTagSplitter>,
    /// Whether [`StreamPart::OutputStarted`] was sent for held-back text.
    reported_held_output: bool,
    tool_calls: ToolCallAccumulator,
    last_usage: Option<TokenUsage>,
    finish_reason: Option<FinishReason>,
    finished: bool,
}

impl OpenAiSseDecoder {
    fn new(
        label: &'static str,
        secret: Option<SecretKey>,
        think: Option<ThinkTagSplitter>,
    ) -> Self {
        Self {
            label,
            secret,
            think,
            reported_held_output: false,
            tool_calls: ToolCallAccumulator::default(),
            last_usage: None,
            finish_reason: None,
            finished: false,
        }
    }

    fn emit_think_segments(segs: Vec<ThinkSegment>, out: &mut VecDeque<StreamPart>) {
        for seg in segs {
            match seg {
                ThinkSegment::Text(t) if !t.is_empty() => out.push_back(StreamPart::Text(t)),
                ThinkSegment::Reasoning(r) if !r.is_empty() => {
                    out.push_back(StreamPart::Reasoning(r));
                }
                _ => {}
            }
        }
    }

    fn finish_inline_think(&mut self, out: &mut VecDeque<StreamPart>) {
        if let Some(mut think) = self.think.take() {
            let mut tail = Vec::new();
            think.finish(&mut tail);
            Self::emit_think_segments(tail, out);
        }
    }

    fn finalize(&mut self, out: &mut VecDeque<StreamPart>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.finish_inline_think(out);

        let truncated = matches!(self.finish_reason, Some(FinishReason::Length));
        let had_tools = self.tool_calls.drain_into(out, truncated);
        if let Some(usage) = self.last_usage.take() {
            out.push_back(StreamPart::Usage(usage));
        }
        let reason = finish_reason_for_turn(self.finish_reason.take(), had_tools);
        out.push_back(StreamPart::Finish(reason));
    }
}

impl SseDecoder for OpenAiSseDecoder {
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
            let clean = redact(&msg, self.secret.as_ref());
            return Err(match status {
                Some(401 | 403) => ProviderError::Auth {
                    message: format!("{}: {clean}", self.label),
                },
                Some(429) => ProviderError::RateLimit {
                    retry_after_secs: None,
                    message: format!("{}: {clean}", self.label),
                },
                Some(code) => ProviderError::Http {
                    status: code,
                    message: format!("{}: {clean}", self.label),
                },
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
                output_tokens: usage.completion_tokens.unwrap_or(0),
                reasoning_tokens: usage
                    .completion_tokens_details
                    .and_then(|d| d.reasoning_tokens)
                    .unwrap_or(0),
                cached_tokens,
                cache_creation_tokens,
            });
        }

        if let Some(choice) = chunk.choices.into_iter().next() {
            if let Some(delta) = choice.delta {
                let explicit_reasoning = delta
                    .reasoning_content
                    .filter(|s| !s.is_empty())
                    .or_else(|| delta.reasoning.filter(|s| !s.is_empty()));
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
                        if think.is_holding_back() && !self.reported_held_output {
                            self.reported_held_output = true;
                            out.push_back(StreamPart::OutputStarted);
                        }
                        Self::emit_think_segments(segs, out);
                    } else {
                        out.push_back(StreamPart::Text(content));
                    }
                }
                if let Some(calls) = delta.tool_calls {
                    for tc in calls {
                        self.tool_calls.push(tc, self.label)?;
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

    fn on_abort(&mut self, out: &mut VecDeque<StreamPart>) {
        self.finish_inline_think(out);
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
                supports_vision: m.vision,
                supports_tools: true,
                supports_reasoning: m.reasoning,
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
            let pricing =
                parse_openrouter_pricing(item.get("pricing")).or_else(|| default_model_pricing(id));
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: ProviderKind::OpenRouter,
                display_name,
                context_window,
                max_output_tokens,
                supports_vision,
                supports_tools,
                supports_reasoning,
                pricing,
            })
        })
        .collect()
}

/// Converts OpenRouter per-token USD pricing strings into per-million-token [`ModelPricing`].
fn parse_openrouter_pricing(pricing: Option<&Value>) -> Option<ModelPricing> {
    let obj = pricing?.as_object()?;
    let parse_per_million = |field: &str| -> Option<f64> {
        let val = obj.get(field)?;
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
    let input = parse_per_million("prompt")?;
    let output = parse_per_million("completion")?;
    let cached = parse_per_million("input_cache_read");
    let cache_write = parse_per_million("input_cache_write");
    Some(ModelPricing {
        input_per_million_usd: input,
        output_per_million_usd: output,
        cached_input_per_million_usd: cached,
        cache_write_input_per_million_usd: cache_write,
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

fn parse_compat_models(kind: ProviderKind, json: &Value) -> Vec<ModelInfo> {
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
            let display_name = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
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
                .unwrap_or(m.vision);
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
                pricing: if kind.is_local() {
                    Some(ModelPricing::free())
                } else {
                    default_model_pricing(id)
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
            };
            let request = ChatRequest::new(model, Vec::new(), params.clone());
            let body = provider
                .build_request_body(&request, provider.initial_options(&request))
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

        // A missing opening tag is accepted only where reasoning is expected,
        // because it holds the start of the response back.
        for (model, by_name, with_effort) in [
            ("Qwen/Qwen3-235B-A22B-Thinking-2507", true, true),
            ("deepseek-ai/DeepSeek-R1-0528", true, true),
            ("deepseek-r1:8b", true, true),
            ("deepseek-r1-distill-llama-70b", true, true),
            ("MiniMaxAI/MiniMax-M2", true, true),
            ("moonshotai/Kimi-K2-Thinking", true, true),
            // Its template always opens the block, unlike other coder models.
            ("agentica-org/DeepCoder-14B-Preview", true, true),
            // Reasoning can be off on the server, so the name is not enough.
            ("zai-org/GLM-4.7", false, true),
            ("moonshotai/Kimi-K2.5", false, true),
            ("deepseek-ai/DeepSeek-V3.1", false, true),
            ("nvidia/Nemotron-3-Nano-30B-A3B", false, true),
            ("qwen3:8b", false, true),
            ("prod-reasoner", false, true),
            // Never held back, even with a level left over from another model.
            ("qwen/qwen3-235b-a22b-2507", false, false),
            ("Qwen/Qwen3-Coder-30B-A3B-Instruct", false, false),
            ("qwen3-coder:30b", false, false),
            ("qwen3-8b-nothink", false, false),
            ("llama3.2", false, false),
            ("llama-3.3-70b-versatile", false, false),
            ("mistral-large-latest", false, false),
            ("openai/gpt-5", false, false),
            ("gpt-5-thinking", false, false),
            ("grok-4-thinking", false, false),
            ("o3", false, false),
            ("anthropic/claude-sonnet-4", false, false),
            ("anthropic/claude-3.7-sonnet:thinking", false, false),
        ] {
            assert_eq!(uses_implicit_open_think(model, false), by_name, "{model}");
            assert_eq!(
                uses_implicit_open_think(model, true),
                with_effort,
                "{model}"
            );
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

    #[test]
    fn model_listings_price_free_variants_at_zero() {
        // No `pricing` object, so both parsers fall back to the built-in table.
        let listing = serde_json::json!({
            "data": [
                { "id": "deepseek/deepseek-r1:free" },
                { "id": "deepseek/deepseek-r1" },
            ]
        });
        for models in [
            parse_compat_models(ProviderKind::OpenAiCompatible, &listing),
            parse_openrouter_models(&listing),
        ] {
            assert_eq!(models.len(), 2);
            assert_eq!(models[0].pricing, Some(ModelPricing::free()));
            assert_eq!(
                models[1].pricing,
                default_model_pricing("deepseek/deepseek-r1")
            );
            assert_ne!(models[1].pricing, Some(ModelPricing::free()));
        }
    }
}
