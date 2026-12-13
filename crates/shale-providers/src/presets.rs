//! Curated OpenAI-compatible provider presets for popular hosted inference APIs.
//!
//! Each [`ProviderPreset`] bundles a verified `https://` endpoint, an OS keychain
//! account identifier (never plaintext credentials), an environment-variable hint,
//! documentation link, and curated default [`ModelInfo`] entries with accurate
//! context windows, capabilities, and per-million-token pricing.

use serde::{Deserialize, Serialize};
use shale_core::ids::ProviderId;
use shale_core::provider::{
    ModelInfo, ModelPricing, ProviderConfig, ProviderKind, default_model_pricing,
};

use crate::error::ProviderError;
use crate::http::validate_base_url;

/// A first-class hosted provider preset that converts cleanly into a
/// [`ProviderConfig`] backed by the OpenAI-compatible transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPreset {
    /// Stable lowercase slug identifying this preset (e.g. `"groq"`, `"deepseek"`).
    pub id: String,
    /// Human-readable provider name shown in settings and model pickers.
    pub display_name: String,
    /// Concise summary of the provider and its strengths.
    pub description: String,
    /// Underlying transport kind (`ProviderKind::OpenAiCompatible`).
    pub kind: ProviderKind,
    /// Pre-filled HTTPS API base URL (no trailing slash).
    pub base_url: String,
    /// OS keychain account identifier used to store the API key securely.
    pub keychain_account: String,
    /// Standard environment variable name documented by the provider.
    pub api_key_env_hint: String,
    /// Official provider API documentation URL.
    pub docs_url: String,
    /// Curated default models with capability flags and USD pricing metadata.
    pub default_models: Vec<ModelInfo>,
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

    /// Looks up a curated model in [`Self::default_models`] by ID (case-insensitive).
    #[must_use]
    pub fn find_model(&self, model_id: &str) -> Option<&ModelInfo> {
        let needle = model_id.trim();
        self.default_models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(needle))
    }

    /// Validates that this preset's `base_url` and `docs_url` satisfy transport
    /// security and SSRF constraints.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if either URL is malformed,
    /// non-HTTPS, or targets a blocked address.
    pub fn validate(&self) -> Result<(), ProviderError> {
        let validated = validate_base_url(self.kind, &self.base_url, true)?;
        if !validated.url.starts_with("https://") {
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
    ModelInfo {
        id: id.to_owned(),
        provider_kind: ProviderKind::OpenAiCompatible,
        display_name: display_name.to_owned(),
        context_window,
        max_output_tokens,
        supports_vision,
        supports_tools,
        supports_reasoning,
        pricing,
    }
}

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
    }
}

/// Returns all built-in OpenAI-compatible provider presets in display order.
#[must_use]
pub fn builtin_provider_presets() -> Vec<ProviderPreset> {
    vec![
        groq_preset(),
        deepseek_preset(),
        together_preset(),
        mistral_preset(),
    ]
}

/// Looks up a built-in provider preset by slug (case-insensitive).
///
/// Accepts canonical IDs (`"groq"`, `"deepseek"`, `"together"`, `"mistral"`)
/// as well as common aliases (`"together-ai"`, `"together_ai"`, `"mistral-ai"`).
#[must_use]
pub fn find_provider_preset(id: &str) -> Option<ProviderPreset> {
    let normalized = id.trim().to_ascii_lowercase();
    let canonical = match normalized.as_str() {
        "groq" => "groq",
        "deepseek" => "deepseek",
        "together" | "together-ai" | "together_ai" => "together",
        "mistral" | "mistral-ai" | "mistral_ai" => "mistral",
        _ => return None,
    };
    builtin_provider_presets()
        .into_iter()
        .find(|preset| preset.id == canonical)
}
