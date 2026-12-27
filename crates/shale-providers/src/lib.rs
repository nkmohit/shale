//! Streaming multi-provider LLM HTTP/SSE clients, local server discovery,
//! and frame-coalesced stream batching for Shale.
//!
//! All 7 [`ProviderKind`] backends are supported behind the unified
//! [`LlmProvider`] trait via [`build_provider`]. API keys are read exclusively
//! from [`SecretKey::expose`] when building sensitive headers, redirects are
//! disabled (`reqwest::redirect::Policy::none()`), and every [`ProviderError`]
//! is scrubbed of credentials and URL query strings.

#![forbid(unsafe_code)]

pub mod anthropic;
pub mod audio;
pub mod catalog;
pub mod coalesce;
pub mod config_import;
mod convert;
pub mod embeddings;
pub mod error;
#[doc(hidden)]
pub mod fuzzing;
pub mod gemini;
mod html_text;
mod http;
pub mod images;
pub mod local_detect;
pub mod local_models;
pub mod openai;
pub mod presets;
mod release_signature;
pub mod sse;
pub mod tool_names;
pub mod traits;
pub mod updater;
pub mod url_context;
pub mod web_search;
mod yaml_config;

use std::sync::Arc;

use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};

pub use anthropic::AnthropicProvider;
pub use audio::{MAX_TRANSCRIPTION_UPLOAD_BYTES, OpenAiAudioClient};
pub use catalog::{anthropic_fallback_catalog, audio_model_capability, gemini_fallback_catalog};
pub use coalesce::{
    CoalesceConfig, CoalescedDelta, CoalescedEvent, CoalescedStream, DEFAULT_COALESCE_WINDOW,
    StreamSummary, coalesce_stream,
};
pub use config_import::{
    ContinueConfigImport, ExternalAppKind, ExternalConfigCandidate, ExternalConfigImport,
    ImportedMcpServer, ImportedMcpTransport, ImportedProviderModel, MAX_CONFIG_IMPORT_BYTES,
    TargetPlatform, ZedSettingsImport, current_target_platform, default_external_config_paths,
    detect_and_import_external_config, external_config_path_from_env,
    external_config_paths_for_platform, import_claude_desktop_mcp_json, import_continue_config,
    import_continue_config_json, import_cursor_mcp_json, import_vscode_mcp_json,
    import_zed_settings_json, is_endpoint_keychain_account, is_same_endpoint, is_secret_env_key,
    is_secret_header_name, looks_like_secret_value, own_endpoint_keychain_account,
    parse_mcp_server_json,
};
pub use convert::{
    ALLOWED_IMAGE_MIMES, ImageLimits, MAX_IMAGE_BASE64_BYTES, MAX_IMAGE_BYTES,
    MAX_INLINE_TEXT_BYTES, MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN,
    MAX_TOOL_IMAGE_BASE64_PER_REQUEST, MAX_TOOL_IMAGES_PER_REQUEST, PORTABLE_IMAGE_LIMITS,
    ToolImageReport, image_limits, image_limits_for_request,
};
pub use embeddings::{MAX_EMBEDDING_BATCH_SIZE, OpenAiEmbeddingClient, resolve_embeddings_url};
pub use error::{
    ProviderError, ProviderResult, is_context_too_long_message, is_quota_message,
    is_rate_limit_message, is_rate_limit_or_quota_message, redact,
};
pub use gemini::{
    GeminiProvider, MAX_SCHEMA_DEPTH, format_fallback_tool_result, sanitize_openapi_schema,
};
pub use html_text::strip_html_to_text;
pub use http::{
    HttpClientPool, ProxySettings, canonical_origin, honors_proxy_settings, is_local_network_url,
    is_loopback_base_url, is_same_origin,
};
pub use images::MAX_GENERATED_IMAGES_PER_TURN;
pub use local_detect::{
    LM_STUDIO_PROBE_BASE, LOCAL_PROBE_TIMEOUT, LocalDetectionReport, LocalServerProbe,
    OLLAMA_PROBE_BASE, detect_local_servers, detect_local_servers_at,
};
pub use local_models::{LocalModelClient, LocalModelError, is_same_server};
pub use openai::{OpenAiProvider, estimate_prompt_tokens};
pub use presets::{
    DiscoveredLocalRuntime, LocalProbeKind, LocalRuntimeTarget, MAX_LOCAL_DISCOVERY_BODY_BYTES,
    MAX_LOCAL_DISCOVERY_TIMEOUT, PresetCategory, ProviderPreset, azure_openai_base_url,
    builtin_provider_presets, cloudflare_ai_gateway_base_url, default_local_runtime_targets,
    discover_local_runtimes, discover_local_runtimes_at, find_provider_preset,
    find_provider_preset_by_url, presets_by_category, read_api_key_from_env, read_api_key_with,
    validate_loopback_probe_url,
};
pub use release_signature::release_trusted_comment;
pub use shale_net::{
    DnsPolicy, ValidatingDnsResolver, is_blocked_ip, is_loopback_ip, is_private_ip,
};
pub use sse::{
    MAX_EVENT_BYTES, MAX_LINE_BYTES, SseEvent, SseParser, ThinkSegment, ThinkTagSplitter,
};
pub use tool_names::{ToolNameMap, ToolRef, is_valid_wire_name, sanitize_tool_name};
pub use traits::{
    ChatRequest, FinishReason, LlmProvider, PAUSED_TURN_REASON, PartStream, PromptReuse, StreamPart,
};
pub use updater::{
    DEFAULT_GITHUB_RELEASE_URL, LinuxPackageFormat, MAX_UPDATE_DOWNLOAD_BYTES,
    MAX_UPDATE_RESPONSE_BYTES, ReleaseUpdateInfo, SemVer, Sha256, TARGET_LINUX_X86_64,
    TARGET_MACOS_ARM64, TARGET_WINDOWS_X86_64, UPDATE_CHECK_TIMEOUT,
    UPDATE_DOWNLOAD_CONNECT_TIMEOUT, UPDATE_DOWNLOAD_IDLE_TIMEOUT, UpdateChecker,
    UpdateDownloadOptions, UpdateDownloadPhase, UpdateError, UpdateStatus, VerifiedUpdateFile,
    ct_eq, current_platform_target, download_verified_asset, download_verified_asset_with_options,
    parse_sha256_sums, sha256, sha256_hex, update_endpoint_is_loopback, verify_bytes_sha256,
    verify_file_sha256,
};
pub use url_context::{
    FetchedUrlContext, MAX_URL_CONTEXT_BYTES, MAX_URL_DOWNLOAD_BYTES, MAX_URL_REDIRECTS,
    URL_CONTEXT_TIMEOUT, fetch_url_context, validate_context_url,
};
pub use web_search::{DEFAULT_WEB_SEARCH_RESULTS, MAX_WEB_SEARCH_RESULTS, WebSearchClient};

/// Builds a concrete [`LlmProvider`] for any [`ProviderKind`].
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if the configured `base_url` is
/// malformed or violates transport security rules (e.g. non-loopback `http://`
/// with credentials).
pub fn build_provider(
    config: &ProviderConfig,
    api_key: Option<SecretKey>,
) -> Result<Arc<dyn LlmProvider>, ProviderError> {
    match config.kind {
        ProviderKind::OpenAi
        | ProviderKind::OpenRouter
        | ProviderKind::OpenAiCompatible
        | ProviderKind::Ollama
        | ProviderKind::LmStudio => Ok(Arc::new(OpenAiProvider::new(config, api_key)?)),
        ProviderKind::Anthropic => Ok(Arc::new(AnthropicProvider::new(config, api_key)?)),
        ProviderKind::Google => Ok(Arc::new(GeminiProvider::new(config, api_key)?)),
    }
}

/// Builds a concrete [`LlmProvider`] for any [`ProviderKind`], reusing hardened
/// HTTP clients from `pool` keyed by `(bypass_proxy, DnsPolicy, proxy fingerprint)`.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if the configured `base_url` is
/// malformed or violates transport security rules.
pub fn build_provider_with_pool(
    config: &ProviderConfig,
    api_key: Option<SecretKey>,
    pool: &HttpClientPool,
) -> Result<Arc<dyn LlmProvider>, ProviderError> {
    match config.kind {
        ProviderKind::OpenAi
        | ProviderKind::OpenRouter
        | ProviderKind::OpenAiCompatible
        | ProviderKind::Ollama
        | ProviderKind::LmStudio => Ok(Arc::new(OpenAiProvider::new_with_pool(
            config, api_key, pool,
        )?)),
        ProviderKind::Anthropic => Ok(Arc::new(AnthropicProvider::new_with_pool(
            config, api_key, pool,
        )?)),
        ProviderKind::Google => Ok(Arc::new(GeminiProvider::new_with_pool(
            config, api_key, pool,
        )?)),
    }
}
