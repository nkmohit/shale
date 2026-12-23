//! Curated OpenAI-compatible provider presets and concurrent loopback local
//! runtime discovery.
//!
//! Each [`ProviderPreset`] bundles a verified endpoint, an OS keychain account
//! identifier (never plaintext credentials), an environment-variable hint with
//! a read-only [`SecretKey`] lookup helper, documentation link, and curated
//! default [`ModelInfo`] entries with accurate context windows, capabilities,
//! and per-million-token pricing.
//!
//! Local inference runtimes (`Ollama`, `LM Studio`, `llama.cpp server`, `vLLM`,
//! `Jan`, `LocalAI`, `MLX LM Server`, `KoboldCpp`) can be probed concurrently
//! on strict loopback addresses via [`discover_local_runtimes`].

use std::collections::HashSet;
use std::time::Duration;

use futures::future::join_all;
use serde::{Deserialize, Serialize};
use shale_core::ids::ProviderId;
use shale_core::provider::{
    ModelInfo, ModelPricing, ProviderConfig, ProviderKind, SecretKey, default_model_pricing,
};
use url::Url;

use crate::catalog::local_model;
use crate::error::ProviderError;
use crate::http::{
    HardenedClient, HostClass, join_url, read_body_capped, shared_loopback_discovery_client,
    validate_base_url,
};
use crate::local_detect::{parse_lm_studio_models, parse_ollama_tags};

/// Upper bound on any local discovery probe timeout so callers cannot hang.
pub const MAX_LOCAL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum response body size read from a local runtime probe (2 MiB).
pub const MAX_LOCAL_DISCOVERY_BODY_BYTES: usize = 2 * 1024 * 1024;

fn default_requires_api_key() -> bool {
    true
}

/// Deployment category for a [`ProviderPreset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetCategory {
    /// Hosted cloud and fast-inference APIs.
    #[default]
    Cloud,
    /// Multi-provider routing proxies and enterprise AI gateways.
    Gateway,
    /// Local loopback inference runtimes running on the user's machine.
    Local,
}

/// A curated provider preset that converts cleanly into a [`ProviderConfig`]
/// backed by Shale's OpenAI-compatible or local provider transports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPreset {
    /// Stable lowercase slug identifying this preset (e.g. `"groq"`, `"deepseek"`).
    pub id: String,
    /// Human-readable provider name shown in settings and model pickers.
    pub display_name: String,
    /// Concise summary of the provider and its strengths.
    pub description: String,
    /// Underlying transport kind (`OpenAiCompatible`, `Ollama`, or `LmStudio`).
    pub kind: ProviderKind,
    /// Pre-filled API base URL (no trailing slash; `https://` for remote, loopback `http://` for local).
    pub base_url: String,
    /// OS keychain account identifier used to store the API key securely.
    pub keychain_account: String,
    /// Standard environment variable name documented by the provider (empty if none).
    pub api_key_env_hint: String,
    /// Official provider API documentation URL (`https://`).
    pub docs_url: String,
    /// Curated default models with capability flags and USD pricing metadata.
    pub default_models: Vec<ModelInfo>,
    /// Deployment category (`cloud`, `gateway`, or `local`).
    #[serde(default)]
    pub category: PresetCategory,
    /// Whether this preset typically requires an API key for requests.
    #[serde(default = "default_requires_api_key")]
    pub requires_api_key: bool,
    /// Whether `base_url` contains placeholder segments (such as Azure resource
    /// name or Cloudflare account/gateway ID) that users should customize.
    #[serde(default)]
    pub url_is_template: bool,
}

impl ProviderPreset {
    /// Converts this preset into a [`ProviderConfig`] ready for [`crate::build_provider`].
    ///
    /// Raw API keys are intentionally excluded; credentials are stored in the OS
    /// keychain under [`Self::keychain_account`].
    #[must_use]
    pub fn to_provider_config(&self) -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::new(),
            kind: self.kind,
            display_name: self.display_name.clone(),
            base_url: self.base_url.clone(),
            enabled: true,
            keychain_account: self.keychain_account.clone(),
        }
    }

    /// Returns `true` if this preset targets a local inference runtime.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self.category, PresetCategory::Local) || self.kind.is_local()
    }

    /// Looks up a curated model in [`Self::default_models`] by ID (case-insensitive).
    #[must_use]
    pub fn find_model(&self, model_id: &str) -> Option<&ModelInfo> {
        let needle = model_id.trim();
        self.default_models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(needle))
    }

    /// Reads the API key from the process environment variable named by
    /// [`Self::api_key_env_hint`], wrapping any non-empty value in a [`SecretKey`].
    ///
    /// Strictly read-only and never logs the variable's value.
    #[must_use]
    pub fn read_env_api_key(&self) -> Option<SecretKey> {
        read_api_key_from_env(&self.api_key_env_hint)
    }

    /// Pure variant of [`Self::read_env_api_key`] backed by a caller-supplied
    /// lookup function, suitable for deterministic testing without process env mutation.
    #[must_use]
    pub fn read_env_api_key_with<F>(&self, lookup: F) -> Option<SecretKey>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        read_api_key_with(&self.api_key_env_hint, lookup)
    }

    /// Validates that this preset's `base_url` and `docs_url` satisfy transport
    /// security and SSRF constraints.
    ///
    /// Hosted presets strictly require `https://`. Local presets (and loopback
    /// proxies such as LiteLLM on `127.0.0.1`) allow `http://` only on strict
    /// loopback addresses. Documentation URLs always require `https://`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if either URL is malformed,
    /// uses an unsafe scheme, or targets a blocked address.
    pub fn validate(&self) -> Result<(), ProviderError> {
        let validated = validate_base_url(self.kind, &self.base_url, self.requires_api_key)?;
        let allow_loopback_http =
            self.category == PresetCategory::Local || self.id.eq_ignore_ascii_case("litellm");
        if !validated.url.starts_with("https://")
            && !(allow_loopback_http && validated.host_class == HostClass::Loopback)
        {
            return Err(ProviderError::InvalidConfig(format!(
                "{}: preset base URL must use https://",
                self.display_name
            )));
        }
        let docs = validate_base_url(ProviderKind::OpenAiCompatible, &self.docs_url, false)?;
        if !docs.url.starts_with("https://") {
            return Err(ProviderError::InvalidConfig(format!(
                "{}: preset docs URL must use https://",
                self.display_name
            )));
        }
        Ok(())
    }
}

/// Validates that `env_var` is a safe POSIX-style identifier (`[A-Za-z_][A-Za-z0-9_]*`).
fn is_valid_env_var_name(env_var: &str) -> bool {
    let mut bytes = env_var.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Read-only helper that looks up an API key from the process environment without
/// ever logging or echoing the secret value.
#[must_use]
pub fn read_api_key_from_env(env_var: &str) -> Option<SecretKey> {
    read_api_key_with(env_var, |name| std::env::var(name).ok())
}

/// Pure read-only API key lookup helper accepting a custom environment lookup closure.
#[must_use]
pub fn read_api_key_with<F>(env_var: &str, lookup: F) -> Option<SecretKey>
where
    F: FnOnce(&str) -> Option<String>,
{
    let name = env_var.trim();
    if !is_valid_env_var_name(name) {
        return None;
    }
    let raw = lookup(name)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(SecretKey::new(trimmed))
}

/// Renders a validated Azure OpenAI base URL from a resource name (and optional
/// deployment path segment).
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if `resource_name` contains invalid
/// hostname characters or if the resulting URL fails security validation.
pub fn azure_openai_base_url(
    resource_name: &str,
    deployment: Option<&str>,
) -> Result<String, ProviderError> {
    let resource = resource_name.trim();
    if resource.is_empty()
        || resource.starts_with('-')
        || resource.ends_with('-')
        || !resource
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(ProviderError::InvalidConfig(
            "Azure OpenAI resource name must contain only ASCII letters, digits, and hyphens"
                .to_owned(),
        ));
    }
    let url = match deployment.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dep) => {
            if !dep
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(ProviderError::InvalidConfig(
                    "Azure OpenAI deployment name contains invalid path characters".to_owned(),
                ));
            }
            format!("https://{resource}.openai.azure.com/openai/deployments/{dep}")
        }
        None => format!("https://{resource}.openai.azure.com/openai/v1"),
    };
    let validated = validate_base_url(ProviderKind::OpenAiCompatible, &url, true)?;
    Ok(validated.url)
}

/// Renders a validated Cloudflare AI Gateway OpenAI-compatible base URL.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if `account_id` or `gateway_id`
/// contains invalid path characters.
pub fn cloudflare_ai_gateway_base_url(
    account_id: &str,
    gateway_id: &str,
) -> Result<String, ProviderError> {
    let account = account_id.trim();
    let gateway = gateway_id.trim();
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    if !valid_seg(account) || !valid_seg(gateway) {
        return Err(ProviderError::InvalidConfig(
            "Cloudflare AI Gateway account_id and gateway_id must be non-empty alphanumeric/hyphen/underscore slugs"
                .to_owned(),
        ));
    }
    let url = format!("https://gateway.ai.cloudflare.com/v1/{account}/{gateway}/compat");
    let validated = validate_base_url(ProviderKind::OpenAiCompatible, &url, true)?;
    Ok(validated.url)
}

#[allow(clippy::too_many_arguments)]
fn preset_model(
    id: &str,
    display_name: &str,
    context_window: u32,
    max_output_tokens: u32,
    supports_vision: bool,
    supports_tools: bool,
    supports_reasoning: bool,
    pricing: Option<ModelPricing>,
) -> ModelInfo {
    preset_model_for(
        ProviderKind::OpenAiCompatible,
        id,
        display_name,
        context_window,
        max_output_tokens,
        supports_vision,
        supports_tools,
        supports_reasoning,
        pricing,
    )
}

#[allow(clippy::too_many_arguments)]
fn preset_model_for(
    provider_kind: ProviderKind,
    id: &str,
    display_name: &str,
    context_window: u32,
    max_output_tokens: u32,
    supports_vision: bool,
    supports_tools: bool,
    supports_reasoning: bool,
    pricing: Option<ModelPricing>,
) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        provider_kind,
        display_name: display_name.to_owned(),
        context_window,
        max_output_tokens,
        supports_vision,
        supports_tools,
        supports_reasoning,
        pricing,
    }
}

// ---------------------------------------------------------------------------
// Original 4 Cloud Presets (order and fields preserved 100% backward-compatible)
// ---------------------------------------------------------------------------

fn groq_preset() -> ProviderPreset {
    ProviderPreset {
        id: "groq".to_owned(),
        display_name: "Groq".to_owned(),
        description: "Ultra-low-latency LPU inference for Llama, DeepSeek, and Qwen models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.groq.com/openai/v1".to_owned(),
        keychain_account: "provider:groq".to_owned(),
        api_key_env_hint: "GROQ_API_KEY".to_owned(),
        docs_url: "https://console.groq.com/docs/openai".to_owned(),
        default_models: vec![
            preset_model(
                "llama-3.3-70b-versatile",
                "Llama 3.3 70B Versatile",
                128_000,
                32_768,
                false,
                true,
                false,
                Some(ModelPricing::new(0.59, 0.79)),
            ),
            preset_model(
                "llama-3.1-8b-instant",
                "Llama 3.1 8B Instant",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.05, 0.08)),
            ),
            preset_model(
                "deepseek-r1-distill-llama-70b",
                "DeepSeek R1 Distill Llama 70B",
                128_000,
                16_384,
                false,
                true,
                true,
                Some(ModelPricing::new(0.75, 0.99)),
            ),
            preset_model(
                "qwen-qwq-32b",
                "Qwen QwQ 32B",
                128_000,
                16_384,
                false,
                true,
                true,
                Some(ModelPricing::new(0.29, 0.39)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn deepseek_preset() -> ProviderPreset {
    ProviderPreset {
        id: "deepseek".to_owned(),
        display_name: "DeepSeek".to_owned(),
        description: "DeepSeek-V3 chat and DeepSeek-R1 reasoning models with prompt caching."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.deepseek.com/v1".to_owned(),
        keychain_account: "provider:deepseek".to_owned(),
        api_key_env_hint: "DEEPSEEK_API_KEY".to_owned(),
        docs_url: "https://api-docs.deepseek.com".to_owned(),
        default_models: vec![
            preset_model(
                "deepseek-chat",
                "DeepSeek Chat (V3)",
                64_000,
                8_192,
                false,
                true,
                false,
                default_model_pricing("deepseek-chat")
                    .or(Some(ModelPricing::with_cached(0.27, 1.10, 0.07))),
            ),
            preset_model(
                "deepseek-reasoner",
                "DeepSeek Reasoner (R1)",
                64_000,
                8_192,
                false,
                false,
                true,
                default_model_pricing("deepseek-reasoner")
                    .or(Some(ModelPricing::with_cached(0.55, 2.19, 0.14))),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn together_preset() -> ProviderPreset {
    ProviderPreset {
        id: "together".to_owned(),
        display_name: "Together AI".to_owned(),
        description: "Hosted open-weights cloud for Llama, DeepSeek R1, and Qwen Coder models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.together.xyz/v1".to_owned(),
        keychain_account: "provider:together".to_owned(),
        api_key_env_hint: "TOGETHER_API_KEY".to_owned(),
        docs_url: "https://docs.together.ai/docs/openai-api-compatibility".to_owned(),
        default_models: vec![
            preset_model(
                "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                "Llama 3.3 70B Instruct Turbo",
                131_072,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.88, 0.88)),
            ),
            preset_model(
                "deepseek-ai/DeepSeek-R1",
                "DeepSeek R1",
                128_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(3.00, 7.00)),
            ),
            preset_model(
                "Qwen/Qwen2.5-Coder-32B-Instruct",
                "Qwen 2.5 Coder 32B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.80, 0.80)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn mistral_preset() -> ProviderPreset {
    ProviderPreset {
        id: "mistral".to_owned(),
        display_name: "Mistral".to_owned(),
        description:
            "Mistral Large, Codestral, and Mistral Small models via Mistral La Plateforme."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.mistral.ai/v1".to_owned(),
        keychain_account: "provider:mistral".to_owned(),
        api_key_env_hint: "MISTRAL_API_KEY".to_owned(),
        docs_url: "https://docs.mistral.ai/api".to_owned(),
        default_models: vec![
            preset_model(
                "mistral-large-latest",
                "Mistral Large",
                128_000,
                16_384,
                false,
                true,
                false,
                default_model_pricing("mistral-large-latest")
                    .or(Some(ModelPricing::new(2.00, 6.00))),
            ),
            preset_model(
                "codestral-latest",
                "Codestral",
                256_000,
                16_384,
                false,
                true,
                false,
                default_model_pricing("codestral-latest").or(Some(ModelPricing::new(0.30, 0.90))),
            ),
            preset_model(
                "mistral-small-latest",
                "Mistral Small",
                128_000,
                16_384,
                true,
                true,
                false,
                default_model_pricing("mistral-small-latest")
                    .or(Some(ModelPricing::new(0.10, 0.30))),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

// ---------------------------------------------------------------------------
// Expanded Cloud, Fast Inference & Gateway Presets
// ---------------------------------------------------------------------------

fn perplexity_preset() -> ProviderPreset {
    ProviderPreset {
        id: "perplexity".to_owned(),
        display_name: "Perplexity".to_owned(),
        description: "Web-grounded Sonar chat and reasoning models with live search citations."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.perplexity.ai".to_owned(),
        keychain_account: "provider:perplexity".to_owned(),
        api_key_env_hint: "PERPLEXITY_API_KEY".to_owned(),
        docs_url: "https://docs.perplexity.ai/getting-started/overview".to_owned(),
        default_models: vec![
            preset_model(
                "sonar-pro",
                "Sonar Pro",
                200_000,
                8_192,
                false,
                false,
                false,
                Some(ModelPricing::new(3.00, 15.00)),
            ),
            preset_model(
                "sonar",
                "Sonar",
                128_000,
                8_192,
                false,
                false,
                false,
                Some(ModelPricing::new(1.00, 1.00)),
            ),
            preset_model(
                "sonar-reasoning-pro",
                "Sonar Reasoning Pro",
                128_000,
                8_192,
                false,
                false,
                true,
                Some(ModelPricing::new(2.00, 8.00)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn xai_preset() -> ProviderPreset {
    ProviderPreset {
        id: "xai".to_owned(),
        display_name: "xAI (Grok)".to_owned(),
        description:
            "Grok flagship, reasoning, and multimodal models via xAI's OpenAI-compatible API."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.x.ai/v1".to_owned(),
        keychain_account: "provider:xai".to_owned(),
        api_key_env_hint: "XAI_API_KEY".to_owned(),
        docs_url: "https://docs.x.ai/docs/overview".to_owned(),
        default_models: vec![
            preset_model(
                "grok-3",
                "Grok 3",
                131_072,
                16_384,
                false,
                true,
                false,
                Some(ModelPricing::new(3.00, 15.00)),
            ),
            preset_model(
                "grok-3-mini",
                "Grok 3 Mini",
                131_072,
                16_384,
                false,
                true,
                true,
                Some(ModelPricing::new(0.30, 0.50)),
            ),
            preset_model(
                "grok-2-vision-1212",
                "Grok 2 Vision",
                32_768,
                8_192,
                true,
                true,
                false,
                Some(ModelPricing::new(2.00, 10.00)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn fireworks_preset() -> ProviderPreset {
    ProviderPreset {
        id: "fireworks".to_owned(),
        display_name: "Fireworks AI".to_owned(),
        description: "High-throughput serverless inference for DeepSeek, Llama, and Qwen models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.fireworks.ai/inference/v1".to_owned(),
        keychain_account: "provider:fireworks".to_owned(),
        api_key_env_hint: "FIREWORKS_API_KEY".to_owned(),
        docs_url: "https://docs.fireworks.ai/api-reference/introduction".to_owned(),
        default_models: vec![
            preset_model(
                "accounts/fireworks/models/deepseek-r1",
                "DeepSeek R1 (Fireworks)",
                128_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(3.00, 8.00)),
            ),
            preset_model(
                "accounts/fireworks/models/deepseek-v3",
                "DeepSeek V3 (Fireworks)",
                128_000,
                16_384,
                false,
                true,
                false,
                Some(ModelPricing::new(0.90, 0.90)),
            ),
            preset_model(
                "accounts/fireworks/models/llama-v3p3-70b-instruct",
                "Llama 3.3 70B Instruct",
                131_072,
                16_384,
                false,
                true,
                false,
                Some(ModelPricing::new(0.90, 0.90)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn cerebras_preset() -> ProviderPreset {
    ProviderPreset {
        id: "cerebras".to_owned(),
        display_name: "Cerebras".to_owned(),
        description: "Wafer-scale ultra-fast inference for Llama and Qwen models.".to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.cerebras.ai/v1".to_owned(),
        keychain_account: "provider:cerebras".to_owned(),
        api_key_env_hint: "CEREBRAS_API_KEY".to_owned(),
        docs_url: "https://inference-docs.cerebras.ai/openai".to_owned(),
        default_models: vec![
            preset_model(
                "llama-3.3-70b",
                "Llama 3.3 70B",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.85, 1.20)),
            ),
            preset_model(
                "llama3.1-8b",
                "Llama 3.1 8B",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.10, 0.10)),
            ),
            preset_model(
                "qwen-3-32b",
                "Qwen 3 32B",
                128_000,
                16_384,
                false,
                true,
                true,
                Some(ModelPricing::new(0.40, 0.80)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn sambanova_preset() -> ProviderPreset {
    ProviderPreset {
        id: "sambanova".to_owned(),
        display_name: "SambaNova".to_owned(),
        description: "RDU-accelerated cloud inference for Llama, DeepSeek, and Qwen Coder models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.sambanova.ai/v1".to_owned(),
        keychain_account: "provider:sambanova".to_owned(),
        api_key_env_hint: "SAMBANOVA_API_KEY".to_owned(),
        docs_url: "https://docs.sambanova.ai/cloud/docs/get-started/overview".to_owned(),
        default_models: vec![
            preset_model(
                "Meta-Llama-3.3-70B-Instruct",
                "Llama 3.3 70B Instruct",
                131_072,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.60, 1.20)),
            ),
            preset_model(
                "DeepSeek-R1",
                "DeepSeek R1",
                32_768,
                8_192,
                false,
                false,
                true,
                Some(ModelPricing::new(5.00, 7.00)),
            ),
            preset_model(
                "Qwen2.5-Coder-32B-Instruct",
                "Qwen 2.5 Coder 32B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.40, 0.80)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn cohere_preset() -> ProviderPreset {
    ProviderPreset {
        id: "cohere".to_owned(),
        display_name: "Cohere".to_owned(),
        description:
            "Command A and Command R+ enterprise models via Cohere's OpenAI compatibility API."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.cohere.ai/compatibility/v1".to_owned(),
        keychain_account: "provider:cohere".to_owned(),
        api_key_env_hint: "COHERE_API_KEY".to_owned(),
        docs_url: "https://docs.cohere.com/docs/compatibility-api".to_owned(),
        default_models: vec![
            preset_model(
                "command-a-03-2025",
                "Command A",
                256_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(2.50, 10.00)),
            ),
            preset_model(
                "command-r-plus-08-2024",
                "Command R+",
                128_000,
                4_096,
                false,
                true,
                false,
                Some(ModelPricing::new(2.50, 10.00)),
            ),
            preset_model(
                "command-r-08-2024",
                "Command R",
                128_000,
                4_096,
                false,
                true,
                false,
                Some(ModelPricing::new(0.15, 0.60)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn github_models_preset() -> ProviderPreset {
    ProviderPreset {
        id: "github-models".to_owned(),
        display_name: "GitHub Models".to_owned(),
        description: "Multi-vendor catalog (GPT-4o, DeepSeek, Llama, Mistral) authenticated with a GitHub token."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://models.inference.ai.azure.com".to_owned(),
        keychain_account: "provider:github-models".to_owned(),
        api_key_env_hint: "GITHUB_TOKEN".to_owned(),
        docs_url: "https://docs.github.com/en/github-models".to_owned(),
        default_models: vec![
            preset_model(
                "gpt-4o",
                "GPT-4o (GitHub Models)",
                128_000,
                16_384,
                true,
                true,
                false,
                default_model_pricing("gpt-4o").or(Some(ModelPricing::new(2.50, 10.00))),
            ),
            preset_model(
                "gpt-4o-mini",
                "GPT-4o Mini (GitHub Models)",
                128_000,
                16_384,
                true,
                true,
                false,
                default_model_pricing("gpt-4o-mini").or(Some(ModelPricing::new(0.15, 0.60))),
            ),
            preset_model(
                "DeepSeek-R1",
                "DeepSeek R1 (GitHub Models)",
                128_000,
                16_384,
                false,
                false,
                true,
                default_model_pricing("deepseek-r1").or(Some(ModelPricing::new(0.55, 2.19))),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn huggingface_preset() -> ProviderPreset {
    ProviderPreset {
        id: "huggingface".to_owned(),
        display_name: "Hugging Face Inference".to_owned(),
        description:
            "Open-weights inference router across thousands of models on Hugging Face Hub."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://router.huggingface.co/v1".to_owned(),
        keychain_account: "provider:huggingface".to_owned(),
        api_key_env_hint: "HF_TOKEN".to_owned(),
        docs_url: "https://huggingface.co/docs/inference-providers/index".to_owned(),
        default_models: vec![
            preset_model(
                "Qwen/Qwen2.5-72B-Instruct",
                "Qwen 2.5 72B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.35, 0.40)),
            ),
            preset_model(
                "meta-llama/Llama-3.3-70B-Instruct",
                "Llama 3.3 70B Instruct",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.59, 0.79)),
            ),
            preset_model(
                "deepseek-ai/DeepSeek-R1",
                "DeepSeek R1",
                128_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(0.55, 2.19)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn nvidia_nim_preset() -> ProviderPreset {
    ProviderPreset {
        id: "nvidia-nim".to_owned(),
        display_name: "NVIDIA NIM".to_owned(),
        description: "GPU-optimized NVIDIA NIM microservices for Llama, Nemotron, and DeepSeek."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://integrate.api.nvidia.com/v1".to_owned(),
        keychain_account: "provider:nvidia-nim".to_owned(),
        api_key_env_hint: "NVIDIA_API_KEY".to_owned(),
        docs_url: "https://docs.api.nvidia.com/nim/reference/llm-apis".to_owned(),
        default_models: vec![
            preset_model(
                "meta/llama-3.3-70b-instruct",
                "Llama 3.3 70B Instruct",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.60, 0.60)),
            ),
            preset_model(
                "deepseek-ai/deepseek-r1",
                "DeepSeek R1",
                128_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(0.55, 2.19)),
            ),
            preset_model(
                "nvidia/llama-3.1-nemotron-70b-instruct",
                "Llama 3.1 Nemotron 70B",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.50, 0.50)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn hyperbolic_preset() -> ProviderPreset {
    ProviderPreset {
        id: "hyperbolic".to_owned(),
        display_name: "Hyperbolic".to_owned(),
        description: "Verifiable open-access GPU inference for DeepSeek R1/V3 and Llama models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.hyperbolic.xyz/v1".to_owned(),
        keychain_account: "provider:hyperbolic".to_owned(),
        api_key_env_hint: "HYPERBOLIC_API_KEY".to_owned(),
        docs_url: "https://docs.hyperbolic.xyz/docs/getting-started".to_owned(),
        default_models: vec![
            preset_model(
                "deepseek-ai/DeepSeek-R1",
                "DeepSeek R1",
                128_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(2.00, 2.00)),
            ),
            preset_model(
                "deepseek-ai/DeepSeek-V3",
                "DeepSeek V3",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.25, 0.25)),
            ),
            preset_model(
                "meta-llama/Llama-3.3-70B-Instruct",
                "Llama 3.3 70B Instruct",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.40, 0.40)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn nebius_preset() -> ProviderPreset {
    ProviderPreset {
        id: "nebius".to_owned(),
        display_name: "Nebius AI".to_owned(),
        description: "European AI cloud studio serving DeepSeek, Llama, and Qwen Coder models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.studio.nebius.com/v1".to_owned(),
        keychain_account: "provider:nebius".to_owned(),
        api_key_env_hint: "NEBIUS_API_KEY".to_owned(),
        docs_url: "https://docs.nebius.com/studio/inference/api".to_owned(),
        default_models: vec![
            preset_model(
                "deepseek-ai/DeepSeek-R1",
                "DeepSeek R1",
                128_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(0.80, 2.40)),
            ),
            preset_model(
                "meta-llama/Llama-3.3-70B-Instruct",
                "Llama 3.3 70B Instruct",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.13, 0.40)),
            ),
            preset_model(
                "Qwen/Qwen2.5-Coder-32B-Instruct",
                "Qwen 2.5 Coder 32B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.08, 0.24)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn siliconflow_preset() -> ProviderPreset {
    ProviderPreset {
        id: "siliconflow".to_owned(),
        display_name: "SiliconFlow".to_owned(),
        description: "Fast OpenAI-compatible inference for DeepSeek V3/R1 and Qwen models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.siliconflow.cn/v1".to_owned(),
        keychain_account: "provider:siliconflow".to_owned(),
        api_key_env_hint: "SILICONFLOW_API_KEY".to_owned(),
        docs_url: "https://docs.siliconflow.cn/en/api-reference/chat-completions/chat-completions"
            .to_owned(),
        default_models: vec![
            preset_model(
                "deepseek-ai/DeepSeek-V3",
                "DeepSeek V3",
                64_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.27, 1.10)),
            ),
            preset_model(
                "deepseek-ai/DeepSeek-R1",
                "DeepSeek R1",
                64_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(0.55, 2.19)),
            ),
            preset_model(
                "Qwen/Qwen2.5-72B-Instruct",
                "Qwen 2.5 72B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.58, 0.58)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn novita_preset() -> ProviderPreset {
    ProviderPreset {
        id: "novita".to_owned(),
        display_name: "Novita AI".to_owned(),
        description: "Cost-effective serverless GPU endpoints for DeepSeek and Llama models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.novita.ai/v3/openai".to_owned(),
        keychain_account: "provider:novita".to_owned(),
        api_key_env_hint: "NOVITA_API_KEY".to_owned(),
        docs_url: "https://novita.ai/docs/api-reference/model-apis-llm-create-chat-completion"
            .to_owned(),
        default_models: vec![
            preset_model(
                "deepseek/deepseek-r1",
                "DeepSeek R1",
                64_000,
                16_384,
                false,
                false,
                true,
                Some(ModelPricing::new(0.80, 2.40)),
            ),
            preset_model(
                "deepseek/deepseek_v3",
                "DeepSeek V3",
                64_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.39, 1.30)),
            ),
            preset_model(
                "meta-llama/llama-3.3-70b-instruct",
                "Llama 3.3 70B Instruct",
                131_072,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::new(0.39, 0.39)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn litellm_preset() -> ProviderPreset {
    ProviderPreset {
        id: "litellm".to_owned(),
        display_name: "LiteLLM Proxy".to_owned(),
        description: "Self-hosted OpenAI-compatible gateway routing across 100+ upstream LLM APIs."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:4000/v1".to_owned(),
        keychain_account: "provider:litellm".to_owned(),
        api_key_env_hint: "LITELLM_API_KEY".to_owned(),
        docs_url: "https://docs.litellm.ai/docs/simple_proxy".to_owned(),
        default_models: vec![
            preset_model(
                "gpt-6.2-sol",
                "GPT-6.2 Sol (via LiteLLM)",
                1_050_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("gpt-6.2-sol").or(Some(ModelPricing::new(2.00, 10.00))),
            ),
            preset_model(
                "claude-sonnet-5-5",
                "Claude Sonnet 5.5 (via LiteLLM)",
                1_000_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("claude-sonnet-5-5").or(Some(ModelPricing::new(2.00, 10.00))),
            ),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn azure_openai_preset() -> ProviderPreset {
    ProviderPreset {
        id: "azure-openai".to_owned(),
        display_name: "Azure OpenAI".to_owned(),
        description: "Enterprise Azure OpenAI Service endpoint (replace `your-resource` with your Azure resource name)."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://your-resource.openai.azure.com/openai/v1".to_owned(),
        keychain_account: "provider:azure-openai".to_owned(),
        api_key_env_hint: "AZURE_OPENAI_API_KEY".to_owned(),
        docs_url: "https://learn.microsoft.com/en-us/azure/ai-services/openai/reference".to_owned(),
        default_models: vec![
            preset_model(
                "gpt-6.3-astra",
                "GPT-6.3 Astra (Azure)",
                1_050_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("gpt-6.3-astra").or(Some(ModelPricing::new(8.00, 40.00))),
            ),
            preset_model(
                "gpt-6.2-sol",
                "GPT-6.2 Sol (Azure)",
                1_050_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("gpt-6.2-sol").or(Some(ModelPricing::new(2.00, 10.00))),
            ),
            preset_model(
                "gpt-6-luna",
                "GPT-6 Luna (Azure)",
                1_050_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("gpt-6-luna").or(Some(ModelPricing::new(0.10, 0.50))),
            ),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: true,
        url_is_template: true,
    }
}

fn vercel_ai_gateway_preset() -> ProviderPreset {
    ProviderPreset {
        id: "vercel-ai-gateway".to_owned(),
        display_name: "Vercel AI Gateway".to_owned(),
        description: "Unified OpenAI-compatible gateway with multi-provider routing and failover."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://ai-gateway.vercel.sh/v1".to_owned(),
        keychain_account: "provider:vercel-ai-gateway".to_owned(),
        api_key_env_hint: "AI_GATEWAY_API_KEY".to_owned(),
        docs_url: "https://vercel.com/docs/ai-gateway".to_owned(),
        default_models: vec![
            preset_model(
                "openai/gpt-6.2-sol",
                "GPT-6.2 Sol (Vercel Gateway)",
                1_050_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("openai/gpt-6.2-sol")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            ),
            preset_model(
                "anthropic/claude-sonnet-5-5",
                "Claude Sonnet 5.5 (Vercel Gateway)",
                1_000_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("anthropic/claude-sonnet-5-5")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            ),
            preset_model(
                "google/gemini-4-hydrogen",
                "Gemini 4 Hydrogen (Vercel Gateway)",
                1_048_576,
                65_536,
                true,
                true,
                true,
                default_model_pricing("google/gemini-4-hydrogen")
                    .or(Some(ModelPricing::new(1.50, 7.50))),
            ),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: true,
        url_is_template: false,
    }
}

fn cloudflare_ai_gateway_preset() -> ProviderPreset {
    ProviderPreset {
        id: "cloudflare-ai-gateway".to_owned(),
        display_name: "Cloudflare AI Gateway".to_owned(),
        description: "Edge caching, analytics, and multi-provider routing (replace account and gateway placeholders)."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://gateway.ai.cloudflare.com/v1/your-account-id/your-gateway-id/compat"
            .to_owned(),
        keychain_account: "provider:cloudflare-ai-gateway".to_owned(),
        api_key_env_hint: "CF_AIG_TOKEN".to_owned(),
        docs_url: "https://developers.cloudflare.com/ai-gateway/usage/chat-completion/".to_owned(),
        default_models: vec![
            preset_model(
                "openai/gpt-6.2-sol",
                "GPT-6.2 Sol (Cloudflare Gateway)",
                1_050_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("openai/gpt-6.2-sol").or(Some(ModelPricing::new(2.00, 10.00))),
            ),
            preset_model(
                "anthropic/claude-sonnet-5-5",
                "Claude Sonnet 5.5 (Cloudflare Gateway)",
                1_000_000,
                128_000,
                true,
                true,
                true,
                default_model_pricing("anthropic/claude-sonnet-5-5")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            ),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: true,
        url_is_template: true,
    }
}

// ---------------------------------------------------------------------------
// Local Inference Runtime Presets (8 strict-loopback runtimes)
// ---------------------------------------------------------------------------

fn ollama_preset() -> ProviderPreset {
    ProviderPreset {
        id: "ollama".to_owned(),
        display_name: "Ollama".to_owned(),
        description: "Local open-weights runtime with automatic model pulling and zero API fees."
            .to_owned(),
        kind: ProviderKind::Ollama,
        base_url: "http://127.0.0.1:11434".to_owned(),
        keychain_account: "provider:ollama".to_owned(),
        api_key_env_hint: String::new(),
        docs_url: "https://github.com/ollama/ollama/blob/main/docs/openai.md".to_owned(),
        default_models: vec![
            preset_model_for(
                ProviderKind::Ollama,
                "qwen4:35b-a3b",
                "Qwen 4 35B A3B",
                1_000_000,
                32_768,
                true,
                true,
                true,
                Some(ModelPricing::free()),
            ),
            preset_model_for(
                ProviderKind::Ollama,
                "llama3.3:70b",
                "Llama 3.3 70B",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
            preset_model_for(
                ProviderKind::Ollama,
                "deepseek-r1:14b",
                "DeepSeek R1 14B",
                64_000,
                8_192,
                false,
                false,
                true,
                Some(ModelPricing::free()),
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn lm_studio_preset() -> ProviderPreset {
    ProviderPreset {
        id: "lm-studio".to_owned(),
        display_name: "LM Studio".to_owned(),
        description: "Desktop GUI and local OpenAI-compatible server for GGUF and MLX models."
            .to_owned(),
        kind: ProviderKind::LmStudio,
        base_url: "http://127.0.0.1:1234/v1".to_owned(),
        keychain_account: "provider:lm_studio".to_owned(),
        api_key_env_hint: String::new(),
        docs_url: "https://lmstudio.ai/docs/developer/openai-compat".to_owned(),
        default_models: vec![
            preset_model_for(
                ProviderKind::LmStudio,
                "qwen2.5-coder-14b-instruct",
                "Qwen 2.5 Coder 14B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
            preset_model_for(
                ProviderKind::LmStudio,
                "llama-3.3-70b-instruct",
                "Llama 3.3 70B Instruct",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn llamacpp_preset() -> ProviderPreset {
    ProviderPreset {
        id: "llamacpp".to_owned(),
        display_name: "llama.cpp server".to_owned(),
        description: "Lightweight C/C++ GGUF inference server (`llama-server`) on localhost:8080."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8080/v1".to_owned(),
        keychain_account: "provider:llamacpp".to_owned(),
        api_key_env_hint: "LLAMA_API_KEY".to_owned(),
        docs_url: "https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md"
            .to_owned(),
        default_models: vec![preset_model(
            "default",
            "Loaded GGUF Model",
            32_768,
            8_192,
            false,
            true,
            false,
            Some(ModelPricing::free()),
        )],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn vllm_preset() -> ProviderPreset {
    ProviderPreset {
        id: "vllm".to_owned(),
        display_name: "vLLM".to_owned(),
        description:
            "High-throughput PagedAttention OpenAI-compatible serving engine on localhost:8000."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8000/v1".to_owned(),
        keychain_account: "provider:vllm".to_owned(),
        api_key_env_hint: "VLLM_API_KEY".to_owned(),
        docs_url: "https://docs.vllm.ai/en/latest/serving/openai_compatible_server.html".to_owned(),
        default_models: vec![
            preset_model(
                "meta-llama/Llama-3.3-70B-Instruct",
                "Llama 3.3 70B Instruct (vLLM)",
                131_072,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
            preset_model(
                "Qwen/Qwen2.5-Coder-32B-Instruct",
                "Qwen 2.5 Coder 32B Instruct (vLLM)",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn jan_preset() -> ProviderPreset {
    ProviderPreset {
        id: "jan".to_owned(),
        display_name: "Jan".to_owned(),
        description:
            "Offline-first desktop AI app exposing an OpenAI-compatible server on localhost:1337."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:1337/v1".to_owned(),
        keychain_account: "provider:jan".to_owned(),
        api_key_env_hint: "JAN_API_KEY".to_owned(),
        docs_url: "https://jan.ai/docs/local-server".to_owned(),
        default_models: vec![
            preset_model(
                "llama3.2-3b-instruct",
                "Llama 3.2 3B Instruct",
                128_000,
                4_096,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
            preset_model(
                "qwen2.5-7b-instruct",
                "Qwen 2.5 7B Instruct",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn localai_preset() -> ProviderPreset {
    ProviderPreset {
        id: "localai".to_owned(),
        display_name: "LocalAI".to_owned(),
        description:
            "Self-hosted drop-in OpenAI replacement supporting multiple backends on localhost:8080."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8080/v1".to_owned(),
        keychain_account: "provider:localai".to_owned(),
        api_key_env_hint: "LOCALAI_API_KEY".to_owned(),
        docs_url: "https://localai.io/features/text-generation/".to_owned(),
        default_models: vec![preset_model(
            "llama-3.2-3b-instruct",
            "Llama 3.2 3B Instruct (LocalAI)",
            32_768,
            8_192,
            false,
            true,
            false,
            Some(ModelPricing::free()),
        )],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn mlx_lm_preset() -> ProviderPreset {
    ProviderPreset {
        id: "mlx-lm".to_owned(),
        display_name: "MLX LM Server".to_owned(),
        description:
            "Apple Silicon native `mlx_lm.server` OpenAI-compatible endpoint on localhost:8080."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8080/v1".to_owned(),
        keychain_account: "provider:mlx-lm".to_owned(),
        api_key_env_hint: String::new(),
        docs_url: "https://github.com/ml-explore/mlx-lm".to_owned(),
        default_models: vec![
            preset_model(
                "mlx-community/Qwen2.5-Coder-14B-Instruct-4bit",
                "Qwen 2.5 Coder 14B (MLX 4-bit)",
                32_768,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
            preset_model(
                "mlx-community/Llama-3.3-70B-Instruct-4bit",
                "Llama 3.3 70B Instruct (MLX 4-bit)",
                128_000,
                8_192,
                false,
                true,
                false,
                Some(ModelPricing::free()),
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

fn koboldcpp_preset() -> ProviderPreset {
    ProviderPreset {
        id: "koboldcpp".to_owned(),
        display_name: "KoboldCpp".to_owned(),
        description: "Single-binary GGUF inference server exposing an OpenAI-compatible API on localhost:5001."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:5001/v1".to_owned(),
        keychain_account: "provider:koboldcpp".to_owned(),
        api_key_env_hint: "KOBOLDCPP_API_KEY".to_owned(),
        docs_url: "https://github.com/LostRuins/koboldcpp/wiki".to_owned(),
        default_models: vec![preset_model(
            "koboldcpp-local",
            "Loaded KoboldCpp Model",
            32_768,
            4_096,
            false,
            false,
            false,
            Some(ModelPricing::free()),
        )],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

/// Returns all built-in provider presets in display order.
///
/// The original four cloud presets (`groq`, `deepseek`, `together`, `mistral`)
/// always appear first to preserve deterministic index ordering for existing callers.
#[must_use]
pub fn builtin_provider_presets() -> Vec<ProviderPreset> {
    vec![
        // Original 4 cloud presets
        groq_preset(),
        deepseek_preset(),
        together_preset(),
        mistral_preset(),
        // Expanded cloud & fast inference
        perplexity_preset(),
        xai_preset(),
        fireworks_preset(),
        cerebras_preset(),
        sambanova_preset(),
        cohere_preset(),
        github_models_preset(),
        huggingface_preset(),
        nvidia_nim_preset(),
        hyperbolic_preset(),
        nebius_preset(),
        siliconflow_preset(),
        novita_preset(),
        // Gateways & proxies
        litellm_preset(),
        azure_openai_preset(),
        vercel_ai_gateway_preset(),
        cloudflare_ai_gateway_preset(),
        // Local inference runtimes
        ollama_preset(),
        lm_studio_preset(),
        llamacpp_preset(),
        vllm_preset(),
        jan_preset(),
        localai_preset(),
        mlx_lm_preset(),
        koboldcpp_preset(),
    ]
}

/// Returns built-in presets filtered by [`PresetCategory`].
#[must_use]
pub fn presets_by_category(category: PresetCategory) -> Vec<ProviderPreset> {
    builtin_provider_presets()
        .into_iter()
        .filter(|p| p.category == category)
        .collect()
}

/// Looks up a built-in provider preset by slug or common alias (case-insensitive).
#[must_use]
pub fn find_provider_preset(id: &str) -> Option<ProviderPreset> {
    let normalized = id.trim().to_ascii_lowercase();
    let canonical = match normalized.as_str() {
        "groq" => "groq",
        "deepseek" | "deep-seek" | "deep_seek" => "deepseek",
        "together" | "together-ai" | "together_ai" | "togetherai" => "together",
        "mistral" | "mistral-ai" | "mistral_ai" | "mistralai" => "mistral",
        "perplexity" | "pplx" | "perplexity-ai" | "perplexity_ai" => "perplexity",
        "xai" | "x-ai" | "x_ai" | "grok" => "xai",
        "fireworks" | "fireworks-ai" | "fireworks_ai" | "fireworksai" => "fireworks",
        "cerebras" | "cerebras-ai" | "cerebras_ai" => "cerebras",
        "sambanova" | "samba-nova" | "samba_nova" | "sambanova-cloud" => "sambanova",
        "cohere" | "cohere-ai" | "cohere_ai" => "cohere",
        "github-models" | "github_models" | "github" | "gh-models" => "github-models",
        "huggingface" | "hugging-face" | "hugging_face" | "hf" | "hf-inference" => "huggingface",
        "nvidia-nim" | "nvidia_nim" | "nvidia" | "nim" => "nvidia-nim",
        "hyperbolic" | "hyperbolic-ai" | "hyperbolic_ai" => "hyperbolic",
        "nebius" | "nebius-ai" | "nebius_ai" | "nebius-studio" => "nebius",
        "siliconflow" | "silicon-flow" | "silicon_flow" => "siliconflow",
        "novita" | "novita-ai" | "novita_ai" => "novita",
        "litellm" | "litellm-proxy" | "litellm_proxy" | "lite-llm" => "litellm",
        "azure-openai" | "azure_openai" | "azure" | "azureopenai" => "azure-openai",
        "vercel-ai-gateway" | "vercel_ai_gateway" | "vercel" | "vercel-gateway" => {
            "vercel-ai-gateway"
        }
        "cloudflare-ai-gateway" | "cloudflare_ai_gateway" | "cloudflare" | "cf-ai-gateway" => {
            "cloudflare-ai-gateway"
        }
        "ollama" => "ollama",
        "lm-studio" | "lm_studio" | "lmstudio" => "lm-studio",
        "llamacpp" | "llama-cpp" | "llama_cpp" | "llama.cpp" | "llama-server" => "llamacpp",
        "vllm" | "v-llm" => "vllm",
        "jan" | "jan-ai" | "jan_ai" => "jan",
        "localai" | "local-ai" | "local_ai" => "localai",
        "mlx-lm" | "mlx_lm" | "mlx" | "mlx-lm-server" | "mlxlm" => "mlx-lm",
        "koboldcpp" | "kobold-cpp" | "kobold_cpp" | "kobold" => "koboldcpp",
        _ => return None,
    };
    builtin_provider_presets()
        .into_iter()
        .find(|preset| preset.id == canonical)
}

/// Attempts to identify a built-in [`ProviderPreset`] from a base URL's host or
/// standard loopback port.
#[must_use]
pub fn find_provider_preset_by_url(base_url: &str) -> Option<ProviderPreset> {
    let parsed = Url::parse(base_url.trim()).ok()?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let id = match host.as_str() {
        "api.groq.com" => "groq",
        "api.deepseek.com" => "deepseek",
        "api.together.xyz" => "together",
        "api.mistral.ai" => "mistral",
        "api.perplexity.ai" => "perplexity",
        "api.x.ai" => "xai",
        "api.fireworks.ai" => "fireworks",
        "api.cerebras.ai" => "cerebras",
        "api.sambanova.ai" => "sambanova",
        "api.cohere.ai" | "api.cohere.com" => "cohere",
        "models.inference.ai.azure.com" => "github-models",
        "router.huggingface.co" | "api-inference.huggingface.co" => "huggingface",
        "integrate.api.nvidia.com" => "nvidia-nim",
        "api.hyperbolic.xyz" => "hyperbolic",
        "api.studio.nebius.com" | "api.studio.nebius.ai" => "nebius",
        "api.siliconflow.cn" | "api.siliconflow.com" => "siliconflow",
        "api.novita.ai" => "novita",
        "ai-gateway.vercel.sh" => "vercel-ai-gateway",
        "gateway.ai.cloudflare.com" => "cloudflare-ai-gateway",
        h if h.ends_with(".openai.azure.com") => "azure-openai",
        "127.0.0.1" | "localhost" | "[::1]" | "::1" => match parsed.port() {
            Some(11434) => "ollama",
            Some(1234) => "lm-studio",
            Some(8000) => "vllm",
            Some(1337) => "jan",
            Some(5001) => "koboldcpp",
            Some(4000) => "litellm",
            Some(8080) => "llamacpp",
            _ => return None,
        },
        _ => return None,
    };
    find_provider_preset(id)
}

/// Returns `true` when requests to `config` run on the user's own hardware, so
/// their tokens cost nothing whatever the model is called.
///
/// [`ProviderKind::is_local`] cannot answer this for llama.cpp, vLLM, Jan,
/// LocalAI, MLX LM or KoboldCpp, which are all [`ProviderKind::OpenAiCompatible`].
/// Those count as local when their base URL is a loopback or private address, or
/// when they were installed from a [`PresetCategory::Local`] preset.
///
/// Two cases stay billable because they relay to a paid API: configurations of a
/// cloud or gateway preset (for example LiteLLM, or Groq behind a loopback
/// proxy), and first-party kinds such as [`ProviderKind::OpenAi`] whose base URL
/// points at a local proxy.
#[must_use]
pub fn is_zero_cost_provider(config: &ProviderConfig) -> bool {
    if config.kind.is_local() {
        return true;
    }
    if config.kind != ProviderKind::OpenAiCompatible {
        return false;
    }
    let Ok(base_url) = validate_base_url(config.kind, &config.base_url, false) else {
        return false;
    };
    let on_local_network = matches!(
        base_url.host_class,
        HostClass::Loopback | HostClass::Private
    );
    let url_preset = find_provider_preset_by_url(&base_url.url);
    let installed_preset = builtin_provider_presets()
        .into_iter()
        .find(|preset| preset.keychain_account == config.keychain_account);
    match installed_preset {
        // A local runtime moved to another host is still self-hosted, unless its
        // URL was changed to that of a known cloud API.
        Some(preset) => preset.is_local() && (on_local_network || url_preset.is_none()),
        None => on_local_network && url_preset.is_none_or(|preset| preset.is_local()),
    }
}

// ---------------------------------------------------------------------------
// Strict Loopback Local Runtime Auto-Discovery
// ---------------------------------------------------------------------------

/// Wire protocol used to probe a local inference server for live models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalProbeKind {
    /// Ollama native `GET /api/tags`.
    OllamaTags,
    /// OpenAI-compatible `GET /v1/models` (or `/models` when base ends with `/v1`).
    OpenAiModels,
    /// KoboldCpp `GET /v1/models` with fallback to `GET /api/v1/model`.
    KoboldCpp,
}

/// Target definition for probing one local inference runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalRuntimeTarget {
    /// Matching preset ID (e.g. `"ollama"`, `"lm-studio"`, `"vllm"`).
    pub preset_id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Provider kind to construct if discovered.
    pub kind: ProviderKind,
    /// Loopback base URL (strictly validated before any network I/O).
    pub base_url: String,
    /// Probe protocol to use for enumerating models.
    pub probe_kind: LocalProbeKind,
}

/// A local inference runtime discovered on localhost along with its live models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredLocalRuntime {
    /// Matching preset ID (e.g. `"ollama"`, `"lm-studio"`, `"llamacpp"`, `"vllm"`).
    pub preset_id: String,
    /// Human-readable runtime display name.
    pub display_name: String,
    /// Underlying [`ProviderKind`] for building an [`crate::LlmProvider`].
    pub kind: ProviderKind,
    /// Normalized loopback base URL.
    pub base_url: String,
    /// Whether the runtime responded as online.
    pub online: bool,
    /// Live chat/completion models reported by the runtime (embedding models excluded).
    pub models: Vec<ModelInfo>,
    /// Optional server fingerprint inferred from HTTP headers or payload metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_server: Option<String>,
}

impl DiscoveredLocalRuntime {
    /// Converts this discovered runtime into a [`ProviderConfig`] ready for [`crate::build_provider`].
    #[must_use]
    pub fn to_provider_config(&self) -> ProviderConfig {
        let keychain_account = find_provider_preset(&self.preset_id)
            .map(|p| p.keychain_account)
            .unwrap_or_else(|| format!("provider:{}", self.preset_id));
        ProviderConfig {
            id: ProviderId::new(),
            kind: self.kind,
            display_name: self.display_name.clone(),
            base_url: self.base_url.clone(),
            enabled: true,
            keychain_account,
        }
    }
}

/// Returns the default strict-loopback probe targets for all 8 supported local
/// inference runtimes.
#[must_use]
pub fn default_local_runtime_targets() -> Vec<LocalRuntimeTarget> {
    vec![
        LocalRuntimeTarget {
            preset_id: "ollama".to_owned(),
            display_name: "Ollama".to_owned(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".to_owned(),
            probe_kind: LocalProbeKind::OllamaTags,
        },
        LocalRuntimeTarget {
            preset_id: "lm-studio".to_owned(),
            display_name: "LM Studio".to_owned(),
            kind: ProviderKind::LmStudio,
            base_url: "http://127.0.0.1:1234/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "llamacpp".to_owned(),
            display_name: "llama.cpp server".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "vllm".to_owned(),
            display_name: "vLLM".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8000/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "jan".to_owned(),
            display_name: "Jan".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:1337/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "localai".to_owned(),
            display_name: "LocalAI".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "mlx-lm".to_owned(),
            display_name: "MLX LM Server".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "koboldcpp".to_owned(),
            display_name: "KoboldCpp".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:5001/v1".to_owned(),
            probe_kind: LocalProbeKind::KoboldCpp,
        },
    ]
}

/// Validates that a local discovery probe URL strictly targets a loopback
/// address (`127.0.0.1`, `::1`, or exact `localhost`) with no credentials,
/// query string, fragment, or control characters.
///
/// Rejects private LAN IPs, link-local / cloud metadata endpoints, unspecified
/// addresses, and public hosts to eliminate SSRF risk.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] for any non-loopback or malformed URL.
pub fn validate_loopback_probe_url(raw: &str) -> Result<String, ProviderError> {
    let validated = validate_base_url(ProviderKind::OpenAiCompatible, raw, false)?;
    if validated.host_class != HostClass::Loopback {
        return Err(ProviderError::InvalidConfig(
            "local runtime discovery only allows strict loopback URLs (127.0.0.1, ::1, localhost)"
                .to_owned(),
        ));
    }
    // Reject subdomain tricks like `evil.localhost` — allow only literal loopback IPs or `localhost`.
    let parsed = Url::parse(&validated.url).map_err(|e| {
        ProviderError::InvalidConfig(format!("invalid loopback discovery URL ({e})"))
    })?;
    let strictly_loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !strictly_loopback {
        return Err(ProviderError::InvalidConfig(
            "local runtime discovery only allows literal loopback hosts (127.0.0.1, ::1, localhost)"
                .to_owned(),
        ));
    }
    Ok(validated.url)
}

/// Concurrently probes all default localhost inference runtimes within `timeout`
/// (clamped to [`MAX_LOCAL_DISCOVERY_TIMEOUT`]) and returns every runtime that
/// responded online with its live model list.
///
/// Uses strict loopback-only URLs, `.no_proxy()`, no redirects, and sends zero
/// credentials. Shared ports (such as `:8080`) are deduplicated using response
/// fingerprinting so a single server is not reported multiple times.
pub async fn discover_local_runtimes(timeout: Duration) -> Vec<DiscoveredLocalRuntime> {
    let targets = default_local_runtime_targets();
    let discovered: Vec<DiscoveredLocalRuntime> = discover_local_runtimes_at(&targets, timeout)
        .await
        .unwrap_or_default();
    deduplicate_shared_endpoints(discovered)
}

/// Concurrently probes a custom list of strict-loopback [`LocalRuntimeTarget`]s
/// within `timeout`, returning all runtimes that responded online.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] before issuing any network request
/// if any target URL is not a strict loopback address.
pub async fn discover_local_runtimes_at(
    targets: &[LocalRuntimeTarget],
    timeout: Duration,
) -> Result<Vec<DiscoveredLocalRuntime>, ProviderError> {
    let mut validated_targets = Vec::with_capacity(targets.len());
    for target in targets {
        let base_url = validate_loopback_probe_url(&target.base_url)?;
        validated_targets.push((target, base_url));
    }

    let bounded = if timeout.is_zero() {
        Duration::from_millis(50)
    } else {
        timeout.min(MAX_LOCAL_DISCOVERY_TIMEOUT)
    };
    let client = shared_loopback_discovery_client()?;

    let futures = validated_targets
        .into_iter()
        .map(|(target, base_url)| probe_runtime(client, target, base_url, bounded));
    let results = join_all(futures).await;
    Ok(results.into_iter().flatten().collect())
}

async fn probe_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    match target.probe_kind {
        LocalProbeKind::OllamaTags => probe_ollama_runtime(client, target, base_url, timeout).await,
        LocalProbeKind::OpenAiModels => {
            probe_openai_runtime(client, target, base_url, timeout).await
        }
        LocalProbeKind::KoboldCpp => {
            probe_koboldcpp_runtime(client, target, base_url, timeout).await
        }
    }
}

async fn probe_ollama_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let url = join_url(root, "api/tags");
    let resp = client.get(&url).timeout(timeout).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let server_hdr = server_header(&resp);
    let body = read_body_capped(resp, MAX_LOCAL_DISCOVERY_BODY_BYTES).await;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    json.get("models").and_then(serde_json::Value::as_array)?;
    let models = parse_ollama_tags(&json);
    Some(DiscoveredLocalRuntime {
        preset_id: target.preset_id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        base_url: root.to_owned(),
        online: true,
        models,
        detected_server: server_hdr.or_else(|| Some("ollama".to_owned())),
    })
}

async fn probe_openai_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    let normalized = base_url.trim_end_matches('/');
    let url = if normalized.ends_with("/v1") {
        join_url(normalized, "models")
    } else {
        join_url(normalized, "v1/models")
    };
    let resp = client.get(&url).timeout(timeout).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let server_hdr = server_header(&resp);
    let body = read_body_capped(resp, MAX_LOCAL_DISCOVERY_BODY_BYTES).await;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    json.get("data").and_then(serde_json::Value::as_array)?;
    let models = parse_openai_compat_models(target.kind, &json);
    let detected_server = server_hdr.or_else(|| infer_owned_by(&json));
    Some(DiscoveredLocalRuntime {
        preset_id: target.preset_id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        base_url: normalized.to_owned(),
        online: true,
        models,
        detected_server,
    })
}

async fn probe_koboldcpp_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    let deadline = tokio::time::Instant::now() + timeout;
    if let Some(found) = probe_openai_runtime(client, target, base_url.clone(), timeout).await {
        return Some(found);
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return None;
    }
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let url = join_url(root, "api/v1/model");
    let resp = client.get(&url).timeout(remaining).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let server_hdr = server_header(&resp);
    let body = read_body_capped(resp, MAX_LOCAL_DISCOVERY_BODY_BYTES).await;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let model_name = json
        .get("result")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let models = vec![local_model(target.kind, model_name, None)];
    Some(DiscoveredLocalRuntime {
        preset_id: target.preset_id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        base_url: base_url.trim_end_matches('/').to_owned(),
        online: true,
        models,
        detected_server: server_hdr.or_else(|| Some("koboldcpp".to_owned())),
    })
}

fn server_header(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::SERVER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn infer_owned_by(json: &serde_json::Value) -> Option<String> {
    json.get("data")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .find_map(|item| {
            item.get("owned_by")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

fn parse_openai_compat_models(kind: ProviderKind, json: &serde_json::Value) -> Vec<ModelInfo> {
    if kind == ProviderKind::LmStudio {
        return parse_lm_studio_models(json);
    }
    let Some(items) = json.get("data").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(serde_json::Value::as_str)?.trim();
            if id.is_empty() || id.to_ascii_lowercase().contains("embed") {
                return None;
            }
            let ctx = item
                .get("max_model_len")
                .or_else(|| item.get("context_length"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            Some(local_model(kind, id, ctx))
        })
        .collect()
}

fn fingerprint_matches_preset(preset_id: &str, fingerprint: &str) -> bool {
    let lower = fingerprint.to_ascii_lowercase();
    match preset_id {
        "llamacpp" => lower.contains("llama.cpp") || lower.contains("llamacpp"),
        "localai" => lower.contains("localai"),
        "mlx-lm" => lower.contains("mlx"),
        "vllm" => lower.contains("vllm"),
        "jan" => lower.contains("jan") || lower.contains("cortex"),
        "koboldcpp" => lower.contains("kobold"),
        "ollama" => lower.contains("ollama"),
        "lm-studio" => lower.contains("lmstudio") || lower.contains("lm-studio"),
        _ => false,
    }
}

fn deduplicate_shared_endpoints(
    discovered: Vec<DiscoveredLocalRuntime>,
) -> Vec<DiscoveredLocalRuntime> {
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut matched_urls: HashSet<String> = HashSet::new();

    for item in &discovered {
        if item
            .detected_server
            .as_deref()
            .is_some_and(|fp| fingerprint_matches_preset(&item.preset_id, fp))
        {
            matched_urls.insert(item.base_url.clone());
        }
    }

    let mut out = Vec::with_capacity(discovered.len());
    for item in discovered {
        if seen_urls.contains(&item.base_url) {
            continue;
        }
        if matched_urls.contains(&item.base_url)
            && !item
                .detected_server
                .as_deref()
                .is_some_and(|fp| fingerprint_matches_preset(&item.preset_id, fp))
        {
            continue;
        }
        seen_urls.insert(item.base_url.clone());
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn zero_cost_covers_local_runtimes_but_not_gateways_or_cloud_apis() {
        let zero_cost = |kind: ProviderKind, base_url: &str, account: &str| {
            let mut config = ProviderConfig::for_kind(kind);
            config.base_url = base_url.to_owned();
            config.keychain_account = account.to_owned();
            is_zero_cost_provider(&config)
        };
        let compat = ProviderKind::OpenAiCompatible;
        let custom = compat.default_keychain_account();

        for preset in builtin_provider_presets() {
            assert_eq!(
                is_zero_cost_provider(&preset.to_provider_config()),
                preset.is_local(),
                "{}",
                preset.id
            );
        }

        // Custom endpoints on this machine or the private network.
        for base_url in [
            "http://127.0.0.1:9999/v1",
            "http://localhost:8080/v1",
            "http://[::1]:8000/v1",
            "https://192.168.1.20:8000/v1",
            "https://gpu-box.lan/v1",
        ] {
            assert!(zero_cost(compat, base_url, custom), "{base_url}");
        }
        // A local preset keeps its category on a public host or on LiteLLM's port.
        assert!(zero_cost(
            compat,
            "https://vllm.example.com/v1",
            "provider:vllm"
        ));
        assert!(zero_cost(
            compat,
            "http://127.0.0.1:4000/v1",
            "provider:vllm"
        ));

        for (kind, base_url, account) in [
            (compat, "https://llm.example.com/v1", custom),
            (compat, "", custom),
            // LiteLLM bills upstream, by default port or by installed preset.
            (compat, "http://127.0.0.1:4000/v1", custom),
            (compat, "https://192.168.1.20:4443/v1", "provider:litellm"),
            // Paid APIs reached through a loopback proxy.
            (compat, "http://127.0.0.1:8787/v1", "provider:groq"),
            (
                ProviderKind::OpenAi,
                "http://127.0.0.1:8787/v1",
                "provider:openai",
            ),
            (compat, "https://api.deepseek.com/v1", "provider:vllm"),
        ] {
            assert!(
                !zero_cost(kind, base_url, account),
                "{kind:?} {base_url} {account}"
            );
        }
    }

    #[tokio::test]
    async fn discover_local_runtimes_reuses_shared_client_and_enforces_per_call_timeout() {
        let c1 = shared_loopback_discovery_client().expect("shared loopback client 1");
        let c2 = shared_loopback_discovery_client().expect("shared loopback client 2");
        assert!(
            std::ptr::eq(c1, c2),
            "discover_local_runtimes_at must reuse a single OnceLock<HardenedClient>"
        );

        // Verify keep-alive connection pooling across repeated discovery calls.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let requests_srv = Arc::clone(&requests);

        let fast_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let requests_conn = Arc::clone(&requests_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        requests_conn.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"data":[{"id":"qwen2.5-coder"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if stream.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let targets = vec![LocalRuntimeTarget {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        }];

        let first = discover_local_runtimes_at(&targets, Duration::from_millis(500))
            .await
            .expect("first discovery");
        let second = discover_local_runtimes_at(&targets, Duration::from_millis(800))
            .await
            .expect("second discovery");
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "repeated discover_local_runtimes_at calls must reuse the shared client connection pool"
        );
        assert!(std::ptr::eq(
            c1,
            shared_loopback_discovery_client().expect("shared loopback client 3")
        ));
        fast_srv.abort();

        // Verify strict per-call timeout on both stalled headers and stalled body,
        // including KoboldCpp fallback not exceeding the single-call timeout budget.
        let slow_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind slow loopback");
        let slow_addr = slow_listener.local_addr().expect("slow addr");
        let slow_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = slow_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let slow_targets = vec![
            LocalRuntimeTarget {
                preset_id: "vllm".into(),
                display_name: "vLLM".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: format!("http://{slow_addr}/v1"),
                probe_kind: LocalProbeKind::OpenAiModels,
            },
            LocalRuntimeTarget {
                preset_id: "koboldcpp".into(),
                display_name: "KoboldCpp".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: format!("http://{slow_addr}/v1"),
                probe_kind: LocalProbeKind::KoboldCpp,
            },
        ];

        let started = Instant::now();
        let timed_out = discover_local_runtimes_at(&slow_targets, Duration::from_millis(100))
            .await
            .expect("stalled loopback targets");
        let elapsed = started.elapsed();
        assert!(timed_out.is_empty());
        assert!(
            elapsed < Duration::from_millis(500),
            "per-call timeout was not strictly enforced: {elapsed:?}"
        );

        slow_srv.abort();
    }
}
