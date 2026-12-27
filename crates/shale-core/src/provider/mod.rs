//! LLM provider definitions, secret handling, model metadata, usage, pricing, and latency.

mod catalog;
#[cfg(test)]
mod catalog_tests;
mod fallback;
#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod latency_tests;
mod price_table;
mod pricing;
mod secret;
mod usage;

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::ProviderId;

pub use catalog::{
    DEFAULT_ANTHROPIC_FAST_MODEL_ID, DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_GOOGLE_MODEL_ID,
    DEFAULT_LOCAL_MODEL_ID, DEFAULT_MODEL_ID, DEFAULT_OPENAI_FAST_MODEL_ID,
    DEFAULT_OPENAI_MODEL_ID, DEFAULT_QUICK_ASK_MODEL_ID, builtin_model_catalog,
};
pub use fallback::{
    MAX_FALLBACK_ATTEMPTS, ProviderErrorClass, is_quota_message, is_quota_message_lower,
    is_rate_limit_message, is_rate_limit_message_lower, is_rate_limit_or_quota_message,
    is_rate_limit_or_quota_message_lower, should_fall_back,
};
pub use price_table::{
    default_model_pricing, default_model_pricing_at, pricing_change_instants,
    scheduled_model_pricing_at,
};
pub use pricing::{
    LongContextPricing, ModelPricing, default_image_price_usd, estimate_cost_for_model,
    estimate_cost_for_model_at, estimate_cost_with_images, estimate_cost_with_images_at,
    is_image_generation_model, next_image_price_usd, pricing_for_model_at,
};
pub use secret::{SecretKey, SecretStore, SecretTransaction};
pub use usage::{ResponseLatency, TokenUsage};

/// Supported model provider backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAi,
    Anthropic,
    Google,
    OpenRouter,
    OpenAiCompatible,
    Ollama,
    LmStudio,
}

impl ProviderKind {
    /// All built-in provider kinds in display order.
    pub const ALL: &'static [Self] = &[
        Self::OpenAi,
        Self::Anthropic,
        Self::Google,
        Self::OpenRouter,
        Self::OpenAiCompatible,
        Self::Ollama,
        Self::LmStudio,
    ];

    /// Human-readable provider display name.
    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Google => "Google Gemini",
            Self::OpenRouter => "OpenRouter",
            Self::OpenAiCompatible => "OpenAI-Compatible",
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
        }
    }

    /// Default API base URL for this provider.
    #[must_use]
    pub const fn default_base_url(&self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::Google => "https://generativelanguage.googleapis.com/v1beta",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::OpenAiCompatible => "",
            Self::Ollama => "http://localhost:11434",
            Self::LmStudio => "http://localhost:1234/v1",
        }
    }

    /// Whether this provider runs locally without cloud API billing.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Ollama | Self::LmStudio)
    }

    /// Whether an API key is typically required for requests.
    #[must_use]
    pub const fn requires_api_key(&self) -> bool {
        !self.is_local()
    }

    /// Standard environment variable name checked as a fallback for this provider.
    #[must_use]
    pub const fn env_var_name(&self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::Google => Some("GEMINI_API_KEY"),
            Self::OpenRouter => Some("OPENROUTER_API_KEY"),
            Self::OpenAiCompatible | Self::Ollama | Self::LmStudio => None,
        }
    }

    /// Default OS keychain account slug for this provider.
    #[must_use]
    pub const fn default_keychain_account(&self) -> &'static str {
        match self {
            Self::OpenAi => "provider:openai",
            Self::Anthropic => "provider:anthropic",
            Self::Google => "provider:google",
            Self::OpenRouter => "provider:openrouter",
            Self::OpenAiCompatible => "provider:openai_compatible",
            Self::Ollama => "provider:ollama",
            Self::LmStudio => "provider:lm_studio",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Persisted configuration for an LLM provider.
///
/// Raw API keys are intentionally excluded from this struct; credentials are
/// referenced exclusively by [`keychain_account`](Self::keychain_account) and
/// stored via a [`SecretStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: ProviderId,
    pub kind: ProviderKind,
    pub display_name: String,
    pub base_url: String,
    pub enabled: bool,
    pub keychain_account: String,
}

impl ProviderConfig {
    /// Creates a new configuration with defaults for the given [`ProviderKind`].
    #[must_use]
    pub fn for_kind(kind: ProviderKind) -> Self {
        Self {
            id: ProviderId::new(),
            kind,
            display_name: kind.display_name().to_owned(),
            base_url: kind.default_base_url().to_owned(),
            enabled: matches!(
                kind,
                ProviderKind::OpenAi
                    | ProviderKind::Anthropic
                    | ProviderKind::Google
                    | ProviderKind::Ollama
            ),
            keychain_account: kind.default_keychain_account().to_owned(),
        }
    }

    /// Returns a deterministic default set of provider configurations.
    #[must_use]
    pub fn default_configs() -> Vec<Self> {
        ProviderKind::ALL
            .iter()
            .enumerate()
            .map(|(idx, &kind)| {
                let mut cfg = Self::for_kind(kind);
                cfg.id = ProviderId::from_uuid(Uuid::from_u128(
                    0x54a1_e000_0000_7000_8000_0000_0001_0000 + idx as u128,
                ));
                cfg
            })
            .collect()
    }
}

/// What happens to changes made while the OS keychain is unavailable.
///
/// Shale checks the keychain once, at startup. If that check answers late, the
/// changes are applied and replace what the keychain holds. If it has failed,
/// nothing is applied before a restart. Every text that calls a secret "session
/// only" must add this, and it has to be true in both cases.
///
/// A macro, so that it can be used in `concat!`.
#[macro_export]
macro_rules! late_keychain_note {
    () => {
        "Shale checks the OS keychain only when it starts. If that check is still waiting and succeeds before a restart, Shale applies your changes there, and they replace what is stored."
    };
}

/// Reasoning effort level for reasoning-capable models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Low => f.write_str("low"),
            Self::Medium => f.write_str("medium"),
            Self::High => f.write_str("high"),
        }
    }
}

/// Capabilities and metadata describing an available model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider_kind: ProviderKind,
    pub display_name: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    /// Whether the model accepts image input.
    ///
    /// `None` means the provider did not say and the model id is not recognized. Only
    /// `Some(false)` may be used to hold back images; an unknown model must never be blocked.
    pub supports_vision: Option<bool>,
    pub supports_tools: bool,
    pub supports_reasoning: bool,
    /// Whether prompts sent to this model produce images instead of (or next
    /// to) text. Absent in catalogs written before the capability existed.
    #[serde(default)]
    pub supports_image_output: bool,
    pub pricing: Option<ModelPricing>,
}

/// Sampling and generation parameters for a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelParams {
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub system_prompt: Option<String>,
    /// Whether MCP tools are offered to the model. Turning it off keeps every MCP server
    /// connected but leaves the tool schemas out of the request.
    #[serde(default = "default_tools_enabled")]
    pub tools_enabled: bool,
    /// The request may only go to this computer or the local network. Set by presets that promise
    /// this ("Local Private"). It travels with every request and is stored with the chat, so the
    /// engine refuses a hosted endpoint even after the preset was edited or deleted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_only: bool,
}

/// Presets and preferences saved before the toggle existed always sent tools.
const fn default_tools_enabled() -> bool {
    true
}

impl Default for ModelParams {
    fn default() -> Self {
        Self {
            temperature: Some(0.7),
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
            system_prompt: None,
            tools_enabled: default_tools_enabled(),
            local_only: false,
        }
    }
}
