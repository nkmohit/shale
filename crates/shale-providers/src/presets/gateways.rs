//! Presets of gateways and of services with an address per customer.

use shale_core::provider::{ModelPricing, ProviderKind, default_model_pricing};

use crate::error::ProviderError;
use crate::http::validate_base_url;

use super::catalog::{PresetModelSpec, preset_model};
use super::{PresetCategory, ProviderPreset};

/// Renders a validated Azure OpenAI base URL from a resource name (and optional
/// deployment path segment).
///
/// Requests sent to Azure OpenAI hosts authenticate with `api-key` for API keys
/// (keeping `Authorization: Bearer` for Entra JWTs or `Bearer `-prefixed
/// tokens), and requests to `/openai/deployments/{dep}` append a default
/// `api-version` query parameter when one is not already present in the base
/// URL.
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

pub(super) fn litellm_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "gpt-6.2-sol",
                display_name: "GPT-6.2 Sol (via LiteLLM)",
                context_window: 1_050_000,
                max_output_tokens: 128_000,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: true,
                pricing: default_model_pricing("gpt-6.2-sol")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            }),
            preset_model(PresetModelSpec {
                id: "claude-sonnet-5-5",
                display_name: "Claude Sonnet 5.5 (via LiteLLM)",
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: true,
                pricing: default_model_pricing("claude-sonnet-5-5")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            }),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn azure_openai_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec { id: "gpt-6.3-astra", display_name: "GPT-6.3 Astra (Azure)", context_window: 1_050_000, max_output_tokens: 128_000, supports_vision: true, supports_tools: true, supports_reasoning: true, pricing: default_model_pricing("gpt-6.3-astra").or(Some(ModelPricing::new(8.00, 40.00))) }),
            preset_model(PresetModelSpec { id: "gpt-6.2-sol", display_name: "GPT-6.2 Sol (Azure)", context_window: 1_050_000, max_output_tokens: 128_000, supports_vision: true, supports_tools: true, supports_reasoning: true, pricing: default_model_pricing("gpt-6.2-sol").or(Some(ModelPricing::new(2.00, 10.00))) }),
            preset_model(PresetModelSpec { id: "gpt-6-luna", display_name: "GPT-6 Luna (Azure)", context_window: 1_050_000, max_output_tokens: 128_000, supports_vision: true, supports_tools: true, supports_reasoning: true, pricing: default_model_pricing("gpt-6-luna").or(Some(ModelPricing::new(0.10, 0.50))) }),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: true,
        url_is_template: true,
    }
}

pub(super) fn vercel_ai_gateway_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "openai/gpt-6.2-sol",
                display_name: "GPT-6.2 Sol (Vercel Gateway)",
                context_window: 1_050_000,
                max_output_tokens: 128_000,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: true,
                pricing: default_model_pricing("openai/gpt-6.2-sol")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            }),
            preset_model(PresetModelSpec {
                id: "anthropic/claude-sonnet-5-5",
                display_name: "Claude Sonnet 5.5 (Vercel Gateway)",
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: true,
                pricing: default_model_pricing("anthropic/claude-sonnet-5-5")
                    .or(Some(ModelPricing::new(2.00, 10.00))),
            }),
            preset_model(PresetModelSpec {
                id: "google/gemini-4-hydrogen",
                display_name: "Gemini 4 Hydrogen (Vercel Gateway)",
                context_window: 1_048_576,
                max_output_tokens: 65_536,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: true,
                pricing: default_model_pricing("google/gemini-4-hydrogen")
                    .or(Some(ModelPricing::new(1.50, 7.50))),
            }),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn cloudflare_ai_gateway_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec { id: "openai/gpt-6.2-sol", display_name: "GPT-6.2 Sol (Cloudflare Gateway)", context_window: 1_050_000, max_output_tokens: 128_000, supports_vision: true, supports_tools: true, supports_reasoning: true, pricing: default_model_pricing("openai/gpt-6.2-sol").or(Some(ModelPricing::new(2.00, 10.00))) }),
            preset_model(PresetModelSpec { id: "anthropic/claude-sonnet-5-5", display_name: "Claude Sonnet 5.5 (Cloudflare Gateway)", context_window: 1_000_000, max_output_tokens: 128_000, supports_vision: true, supports_tools: true, supports_reasoning: true, pricing: default_model_pricing("anthropic/claude-sonnet-5-5")
                    .or(Some(ModelPricing::new(2.00, 10.00))) }),
        ],
        category: PresetCategory::Gateway,
        requires_api_key: true,
        url_is_template: true,
    }
}
