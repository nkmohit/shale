//! Google Gemini `:streamGenerateContent?alt=sse` client and paginated model listing.
//!
//! Credentials are sent exclusively via the sensitive `x-goog-api-key` header —
//! never as a `?key=` query parameter.

mod contents;
mod models;
mod schema;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use shale_core::outside_text::clean_outside_text;
use shale_core::provider::{ModelInfo, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};
use tokio_util::sync::CancellationToken;

use crate::catalog::{gemini_fallback_catalog, gemini_supports_thinking, is_gemini_3_or_newer};
use crate::convert::{
    ToolImages, bare_model, may_be_tool_image_rejection, reasoning_origin, system_text,
};
use crate::error::ProviderError;
use crate::http::{
    DEFAULT_IDLE_TIMEOUT, FallbackUrl, HardenedClient, HttpClientPool, ReqCtx, RetryRule,
    StreamRequest, build_provider_clients, drive_sse, is_api_version_segment, join_url,
    sensitive_header, validate_base_url, with_api_version,
};
use crate::images::{IMAGE_REQUEST_TIMEOUT, MAX_IMAGE_RESPONSE_BYTES};
use crate::sse::MAX_EVENT_BYTES;
use crate::traits::{ChatRequest, LlmProvider, PartStream};

pub use contents::format_fallback_tool_result;
use contents::{TOOL_IMAGE_RULES, ThinkingMode, serialize_contents, thinking_budget_for_model};
use models::{GeminiModelsPage, map_gemini_model};
pub use schema::{MAX_SCHEMA_DEPTH, sanitize_openapi_schema};
use stream::GeminiSseDecoder;
pub(crate) use stream::sse_decoder_for_fuzzing;

const MAX_MODEL_PAGES: usize = 20;

/// Client for the Google Gemini Generative Language API.
pub struct GeminiProvider {
    /// See [`LlmProvider::reasoning_origin`].
    reasoning_origin: String,
    chat_base: FallbackUrl,
    models_base: FallbackUrl,
    api_key: Option<SecretKey>,
    stream_client: HardenedClient,
    meta_client: HardenedClient,
    idle_timeout: Duration,
}

impl fmt::Debug for GeminiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiProvider")
            .field("base_url", &self.chat_base.current())
            .field("has_api_key", &self.api_key.is_some())
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

/// Appends `/v1beta` to a Gemini base URL that has no version segment.
///
/// Vertex AI publisher bases (`.../v1/publishers/google`) carry their version
/// earlier in the path, possibly behind a gateway prefix, and take `/models/...`
/// directly, so they stay unchanged.
fn gemini_api_base(base: &str) -> String {
    let is_vertex_publisher = url::Url::parse(base).is_ok_and(|url| {
        let segments: Vec<&str> = url
            .path_segments()
            .map(Iterator::collect)
            .unwrap_or_default();
        matches!(
            segments.as_slice(),
            [prefix @ .., "publishers", _] if prefix.iter().any(|s| is_api_version_segment(s))
        )
    });
    if is_vertex_publisher {
        base.to_owned()
    } else {
        with_api_version(base, "v1beta")
    }
}

impl GeminiProvider {
    /// Constructs a validated Gemini client.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// `config.kind` is not [`ProviderKind::Google`].
    pub fn new(config: &ProviderConfig, api_key: Option<SecretKey>) -> Result<Self, ProviderError> {
        Self::build(config, api_key, None, None)
    }

    /// Constructs a validated Gemini client reusing hardened HTTP clients from `pool`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// `config.kind` is not [`ProviderKind::Google`].
    pub fn new_with_pool(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, ProviderError> {
        Self::build(config, api_key, None, Some(pool))
    }

    /// Constructs a validated Gemini client backed by a custom inner DNS
    /// resolver wrapped in [`crate::ValidatingDnsResolver`] (primarily for testing).
    ///
    /// Proxies are disabled so connect-time DNS validation always sees the
    /// target host, even when `HTTPS_PROXY` is set in the environment.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `config.base_url` is invalid or
    /// `config.kind` is not [`ProviderKind::Google`].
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
        if config.kind != ProviderKind::Google {
            return Err(ProviderError::InvalidConfig(format!(
                "{} is not Google Gemini",
                config.kind.display_name()
            )));
        }
        let api_key = api_key.filter(|k| !k.is_empty());
        let base_url = validate_base_url(config.kind, &config.base_url, api_key.is_some())?;
        let chat_base = FallbackUrl::new(gemini_api_base(&base_url.url), &base_url.url);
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
        })
    }

    /// Overrides the per-chunk stream idle timeout (primarily for tests).
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    fn label(&self) -> &'static str {
        ProviderKind::Google.display_name()
    }

    fn build_headers(&self, accept_sse: bool) -> Result<HeaderMap, ProviderError> {
        let key = self.api_key.as_ref().ok_or_else(|| ProviderError::Auth {
            message: format!("{}: API key is not configured", self.label()),
        })?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if accept_sse {
            headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        }
        let hv = sensitive_header("", key, self.label())?;
        headers.insert(HeaderName::from_static("x-goog-api-key"), hv);
        Ok(headers)
    }

    /// Path and query of the streaming endpoint, relative to the API base.
    fn stream_path(&self, model: &str) -> Result<String, ProviderError> {
        let bare = model.trim().trim_start_matches("models/");
        if bare.is_empty() || bare.contains(['/', '?', '#', ' ']) {
            return Err(ProviderError::InvalidConfig(format!(
                "{}: invalid model id `{model}`",
                self.label()
            )));
        }
        Ok(format!("models/{bare}:streamGenerateContent?alt=sse"))
    }

    fn build_request_body(
        &self,
        req: &ChatRequest,
        thinking_mode: ThinkingMode,
        tool_images: &ToolImages,
    ) -> Result<Value, ProviderError> {
        let mut body = Map::new();

        if let Some(sys) = system_text(&req.params, &req.messages) {
            body.insert(
                "systemInstruction".into(),
                json!({ "parts": [{ "text": sys }] }),
            );
        }

        body.insert(
            "contents".into(),
            Value::Array(serialize_contents(
                req,
                &self.reasoning_origin,
                tool_images,
            )?),
        );

        let mut gen_cfg = Map::new();
        if let Some(temp) = req.params.temperature {
            gen_cfg.insert("temperature".into(), json!(temp.clamp(0.0, 2.0)));
        }
        if let Some(top_p) = req.params.top_p {
            gen_cfg.insert("topP".into(), json!(top_p.clamp(0.0, 1.0)));
        }
        if let Some(max_out) = req.params.max_tokens {
            gen_cfg.insert("maxOutputTokens".into(), json!(max_out.max(1)));
        }
        // Image models return images only when asked for the modality, and reject
        // `thinkingConfig` and function declarations.
        let image_output = req.wants_image_output();
        if image_output {
            gen_cfg.insert("responseModalities".into(), json!(["TEXT", "IMAGE"]));
        }
        if let Some(effort) = req.params.reasoning_effort
            && !image_output
            && gemini_supports_thinking(&req.model)
        {
            match thinking_mode {
                ThinkingMode::Budget => {
                    let budget = thinking_budget_for_model(&req.model, effort);
                    gen_cfg.insert(
                        "thinkingConfig".into(),
                        json!({
                            "includeThoughts": true,
                            "thinkingBudget": budget,
                        }),
                    );
                }
                ThinkingMode::Level => {
                    let level = match effort {
                        ReasoningEffort::Low => "low",
                        ReasoningEffort::Medium => "medium",
                        ReasoningEffort::High => "high",
                    };
                    gen_cfg.insert(
                        "thinkingConfig".into(),
                        json!({
                            "includeThoughts": true,
                            "thinkingLevel": level,
                        }),
                    );
                }
                ThinkingMode::Disabled => {}
            }
        } else if req.minimize_reasoning && gemini_supports_thinking(&req.model) {
            // Gemini thinks by default and counts it toward `maxOutputTokens`.
            match thinking_mode {
                ThinkingMode::Budget => {
                    // 2.5 Pro cannot turn thinking off. 128 is its lowest budget.
                    let is_pro = bare_model(&req.model).starts_with("gemini-2.5-pro");
                    let budget = if is_pro { 128 } else { 0 };
                    gen_cfg.insert("thinkingConfig".into(), json!({ "thinkingBudget": budget }));
                }
                ThinkingMode::Level => {
                    gen_cfg.insert("thinkingConfig".into(), json!({ "thinkingLevel": "low" }));
                }
                ThinkingMode::Disabled => {}
            }
        }
        if !gen_cfg.is_empty() {
            body.insert("generationConfig".into(), Value::Object(gen_cfg));
        }

        if !req.tools.is_empty() && !image_output {
            let decls: Vec<Value> = req
                .wire_tools()
                .map(|(wire_name, spec)| {
                    let mut decl = Map::new();
                    decl.insert("name".into(), Value::String(wire_name));
                    decl.insert(
                        "description".into(),
                        Value::String(clean_outside_text(&spec.description)),
                    );
                    decl.insert(
                        "parameters".into(),
                        sanitize_openapi_schema(&spec.input_schema),
                    );
                    Value::Object(decl)
                })
                .collect();
            body.insert("tools".into(), json!([{ "functionDeclarations": decls }]));
        }

        Ok(Value::Object(body))
    }
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Google
    }

    fn reasoning_origin(&self) -> Option<String> {
        Some(self.reasoning_origin.clone())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let Ok(headers) = self.build_headers(false) else {
            return Ok(gemini_fallback_catalog());
        };
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };

        let mut models = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut seen_tokens = HashSet::new();
        let mut page_token: Option<String> = None;

        for _ in 0..MAX_MODEL_PAGES {
            let path = match &page_token {
                Some(tok) => format!(
                    "models?pageSize=1000&pageToken={}",
                    url::form_urlencoded::byte_serialize(tok.as_bytes()).collect::<String>()
                ),
                None => "models?pageSize=1000".to_owned(),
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
                    tracing::debug!(error = %e, "gemini model list failed; using fallback catalog");
                    return Ok(if models.is_empty() {
                        gemini_fallback_catalog()
                    } else {
                        models
                    });
                }
            };

            let page: GeminiModelsPage = match serde_json::from_value(json) {
                Ok(p) => p,
                Err(_) => break,
            };

            for item in page.models {
                if let Some(info) = map_gemini_model(item)
                    && seen_ids.insert(info.id.clone())
                {
                    models.push(info);
                }
            }

            match page.next_page_token {
                Some(tok) if !tok.is_empty() && seen_tokens.insert(tok.clone()) => {
                    page_token = Some(tok);
                }
                _ => break,
            }
        }

        if models.is_empty() {
            Ok(gemini_fallback_catalog())
        } else {
            Ok(models)
        }
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<PartStream, ProviderError> {
        let path = self.stream_path(&req.model)?;
        let headers = self.build_headers(true)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: if req.wants_image_output() {
                RetryRule::OnlyIfNotStarted
            } else {
                RetryRule::Transient
            },
        };

        let mut mode = if is_gemini_3_or_newer(&req.model) {
            ThinkingMode::Level
        } else {
            ThinkingMode::Budget
        };

        let mut attempts = 0;
        let mut tool_images = ToolImages::select(&req, TOOL_IMAGE_RULES);
        let (resp, body) = loop {
            let body = self.build_request_body(&req, mode, &tool_images)?;
            let sent_thinking = body
                .get("generationConfig")
                .and_then(|gc| gc.get("thinkingConfig"))
                .is_some();

            match self
                .chat_base
                .send_request(
                    |base| {
                        self.stream_client
                            .post(join_url(base, &path))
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
                }) if !tool_images.is_empty() && may_be_tool_image_rejection(status, message) => {
                    tracing::debug!(status, "retrying Gemini request without tool images");
                    req.tool_image_report.set_refused();
                    tool_images = ToolImages::default();
                }
                Err(ProviderError::Http {
                    status: 400,
                    ref message,
                }) if sent_thinking => {
                    let lower = message.to_ascii_lowercase();
                    let next_mode = match mode {
                        ThinkingMode::Budget => {
                            if lower.contains("thinkingbudget") || lower.contains("thinking_budget")
                            {
                                Some(ThinkingMode::Level)
                            } else if lower.contains("thinkingconfig")
                                || lower.contains("thinking_config")
                                || lower.contains("includethoughts")
                                || lower.contains("include_thoughts")
                                || lower.contains("thinking")
                            {
                                Some(ThinkingMode::Disabled)
                            } else {
                                None
                            }
                        }
                        ThinkingMode::Level => {
                            if lower.contains("thinkinglevel")
                                || lower.contains("thinking_level")
                                || lower.contains("thinkingconfig")
                                || lower.contains("thinking_config")
                                || lower.contains("includethoughts")
                                || lower.contains("include_thoughts")
                                || lower.contains("thinking")
                            {
                                Some(ThinkingMode::Disabled)
                            } else {
                                None
                            }
                        }
                        ThinkingMode::Disabled => None,
                    };
                    let Some(next) = next_mode else {
                        return Err(ProviderError::Http {
                            status: 400,
                            message: message.clone(),
                        });
                    };
                    mode = next;
                }
                Err(e) => return Err(e),
            }
        };

        // A whole image arrives in one event, so image requests need a cap that fits
        // the largest accepted image. Chat streams keep the smaller default.
        // Nothing is streamed while the image renders, which can outlast the chat
        // idle timeout.
        let (max_event_bytes, idle_timeout) = if req.wants_image_output() {
            (
                MAX_IMAGE_RESPONSE_BYTES,
                self.idle_timeout.max(IMAGE_REQUEST_TIMEOUT),
            )
        } else {
            (MAX_EVENT_BYTES, self.idle_timeout)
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
            retry: ctx.retry,
            max_event_bytes,
            header_timeout: req.response_header_timeout,
        };
        let secret = self.api_key.clone();
        Ok(drive_sse(
            resp,
            request,
            move || GeminiSseDecoder::new(secret.clone()),
            cancel,
            idle_timeout,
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
                        .get(join_url(base, "models?pageSize=1"))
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
