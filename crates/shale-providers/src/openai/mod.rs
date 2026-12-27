//! OpenAI and OpenAI-compatible provider client.
//!
//! Supports `OpenAi`, `OpenRouter`, `OpenAiCompatible`, `Ollama` (through its native
//! API, with `/v1` as the fallback), and `LmStudio`.

mod local_runtime;
mod messages;
mod models;
mod options;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use shale_core::local_runtime::{LoadedModel, ServedContext};
use shale_core::outside_text::clean_outside_text;
use shale_core::provider::{
    ModelInfo, ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey,
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::catalog::is_openai_reasoning_model;
use crate::convert::{
    ToolImageRules, ToolImages, image_limits, may_be_tool_image_rejection, object_schema,
    reasoning_origin,
};
use crate::error::ProviderError;
use crate::http::{
    BaseUrl, DEFAULT_IDLE_TIMEOUT, HardenedClient, HttpClientPool, ReqCtx, RetryRule,
    StreamRequest, build_provider_clients, drive_sse, get_json, insert_openai_auth_header,
    join_url, send_request, validate_base_url, with_azure_api_version,
};
use crate::images::{ImageEndpoint, generate_images};
use crate::local_detect::{
    MODEL_CAPABILITY_TIMEOUT, load_model_capabilities, parse_lm_studio_models, parse_ollama_tags,
};
use crate::sse::MAX_EVENT_BYTES;
use crate::traits::{ChatRequest, LlmProvider, PartStream};

pub use local_runtime::estimate_prompt_tokens;

use messages::{
    ReasoningReplay, missing_history_reasoning_help, rejects_replayed_reasoning, serialize_messages,
};
use models::{
    parse_compat_models, parse_ollama_v1_models, parse_openai_models, parse_openrouter_models,
};
use options::{
    OpenAiRequestOptions, TEMPERATURE, TOP_P, TokenCap, openai_refuses_sampling,
    params_missing_from, refuses_tools, says_unsupported,
};
pub(crate) use stream::sse_decoder_for_fuzzing;
use stream::{OpenAiSseDecoder, should_split_inline_think};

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
            insert_openai_auth_header(&mut headers, &self.base_url.url, key, self.label())?;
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
            if self.kind == ProviderKind::OpenRouter {
                // Older OpenRouter deployments required this flag to emit `usage.cost`.
                body.insert("usage".into(), json!({ "include": true }));
            }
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
                            "description": clean_outside_text(&spec.description),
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

        let url = with_azure_api_version(join_url(&self.api_base(), "models"));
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
                    local_only: req.params.local_only,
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
        let url = with_azure_api_version(join_url(&self.api_base(), "chat/completions"));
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
