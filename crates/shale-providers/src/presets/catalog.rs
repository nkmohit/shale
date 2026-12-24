//! The list of all presets and how to find one.

use shale_core::provider::{ModelInfo, ModelPricing, ProviderKind};
use shale_core::vision::vision_support_by_name;
use url::Url;

use super::cloud::{
    cerebras_preset, cohere_preset, deepseek_preset, fireworks_preset, github_models_preset,
    groq_preset, huggingface_preset, hyperbolic_preset, mistral_preset, nebius_preset,
    novita_preset, nvidia_nim_preset, perplexity_preset, sambanova_preset, siliconflow_preset,
    together_preset, xai_preset,
};
use super::gateways::{
    azure_openai_preset, cloudflare_ai_gateway_preset, litellm_preset, vercel_ai_gateway_preset,
};
use super::local::{
    jan_preset, koboldcpp_preset, llamacpp_preset, lm_studio_preset, localai_preset, mlx_lm_preset,
    ollama_preset, vllm_preset,
};
use super::{PresetCategory, ProviderPreset};

#[allow(clippy::too_many_arguments)]
pub(super) fn preset_model(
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
pub(super) fn preset_model_for(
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
        // Presets are static, so a missing vision flag only counts as "text-only" when the
        // model family confirms it. Placeholders such as `default` stay unknown.
        supports_vision: if supports_vision {
            Some(true)
        } else {
            vision_support_by_name(provider_kind, id).filter(|supported| !supported)
        },
        supports_tools,
        supports_reasoning,
        supports_image_output: false,
        pricing,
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
