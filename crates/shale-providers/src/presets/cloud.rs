//! Presets of hosted model providers.

use shale_core::provider::{ModelPricing, ProviderKind, default_model_pricing};

use super::catalog::preset_model;
use super::{PresetCategory, ProviderPreset};

// ---------------------------------------------------------------------------
// Original 4 Cloud Presets (order and fields preserved 100% backward-compatible)
// ---------------------------------------------------------------------------

/// Last verified 2026-12-23 against `console.groq.com/docs/models` and
/// `console.groq.com/docs/deprecations`.
///
/// Only Groq's production, self-serve chat models are listed. The Llama ids are
/// enterprise-only since 2026-08-16, and `qwen/qwen3.8-27b` is a preview model.
pub(super) fn groq_preset() -> ProviderPreset {
    ProviderPreset {
        id: "groq".to_owned(),
        display_name: "Groq".to_owned(),
        description: "Ultra-low-latency LPU inference for OpenAI gpt-oss open-weight models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.groq.com/openai/v1".to_owned(),
        keychain_account: "provider:groq".to_owned(),
        api_key_env_hint: "GROQ_API_KEY".to_owned(),
        docs_url: "https://console.groq.com/docs/openai".to_owned(),
        default_models: vec![
            preset_model(
                "openai/gpt-oss-120b",
                "GPT-OSS 120B",
                131_072,
                65_536,
                false,
                true,
                true,
                Some(ModelPricing::with_cached(0.33, 0.71, 0.17)),
            ),
            preset_model(
                "openai/gpt-oss-20b",
                "GPT-OSS 20B",
                131_072,
                65_536,
                false,
                true,
                true,
                Some(ModelPricing::with_cached(0.17, 0.36, 0.09)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

/// Last verified 2026-12-23 against `api-docs.deepseek.com/quick_start/pricing`
/// and `api-docs.deepseek.com/updates`.
///
/// `deepseek-chat` and `deepseek-reasoner` were discontinued on 2026-07-24. Prices
/// come from the core table, which holds DeepSeek's peak rates.
pub(super) fn deepseek_preset() -> ProviderPreset {
    ProviderPreset {
        id: "deepseek".to_owned(),
        display_name: "DeepSeek".to_owned(),
        description:
            "DeepSeek V4.1 Flash and V4 Pro reasoning models with 1M context and prompt caching."
                .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.deepseek.com/v1".to_owned(),
        keychain_account: "provider:deepseek".to_owned(),
        api_key_env_hint: "DEEPSEEK_API_KEY".to_owned(),
        docs_url: "https://api-docs.deepseek.com".to_owned(),
        default_models: vec![
            preset_model(
                "deepseek-flash",
                "DeepSeek V4.1 Flash",
                1_000_000,
                384_000,
                true,
                true,
                true,
                default_model_pricing("deepseek-flash"),
            ),
            preset_model(
                "deepseek-v4-pro",
                "DeepSeek V4 Pro",
                1_000_000,
                384_000,
                false,
                true,
                true,
                default_model_pricing("deepseek-v4-pro"),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

/// Last verified 2026-12-23 against `docs.together.ai/docs/serverless-models`,
/// `/docs/recommended-models`, and `/docs/deprecations`.
///
/// The ids are Together's own picks for chat, coding agents, mid-size general
/// purpose, and small and fast. Together publishes no per-model output limit, so
/// 16,384 is Shale's conservative placeholder rather than a provider limit.
pub(super) fn together_preset() -> ProviderPreset {
    ProviderPreset {
        id: "together".to_owned(),
        display_name: "Together AI".to_owned(),
        description: "Hosted open-weights cloud for Kimi, GLM, DeepSeek, and Qwen models."
            .to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.together.xyz/v1".to_owned(),
        keychain_account: "provider:together".to_owned(),
        api_key_env_hint: "TOGETHER_API_KEY".to_owned(),
        docs_url: "https://docs.together.ai/docs/openai-api-compatibility".to_owned(),
        default_models: vec![
            preset_model(
                "moonshotai/Kimi-K3.1-Pro",
                "Kimi K3.1 Pro",
                1_048_576,
                16_384,
                true,
                true,
                true,
                Some(ModelPricing::with_cached(2.00, 10.00, 0.20)),
            ),
            preset_model(
                "zai-org/GLM-5.3",
                "GLM-5.3",
                1_048_575,
                16_384,
                false,
                true,
                true,
                Some(ModelPricing::with_cached(1.26, 3.96, 0.234)),
            ),
            preset_model(
                "deepseek-ai/DeepSeek-V4.1-Flash-1017",
                "DeepSeek V4.1 Flash 1017",
                1_000_000,
                16_384,
                false,
                true,
                true,
                Some(ModelPricing::with_cached(0.30, 1.20, 0.006)),
            ),
            preset_model(
                "Qwen/Qwen3.5-9B",
                "Qwen3.5 9B",
                262_144,
                16_384,
                true,
                true,
                true,
                Some(ModelPricing::new(0.17, 0.25)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

/// Last verified 2026-12-23 against `docs.mistral.ai/models` and
/// `docs.mistral.ai/inference/pricing`.
///
/// `mistral-large-latest` is Mistral Large 4 and `mistral-small-latest` is Mistral
/// Small 4. `codestral-latest` is omitted because it retires on 2026-12-31 with no
/// named replacement. Mistral publishes no output limit for these two models, so
/// 16,384 is Shale's conservative placeholder rather than a provider limit.
pub(super) fn mistral_preset() -> ProviderPreset {
    ProviderPreset {
        id: "mistral".to_owned(),
        display_name: "Mistral".to_owned(),
        description:
            "Mistral Large and Mistral Small multimodal reasoning models via Mistral La Plateforme."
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
                1_000_000,
                16_384,
                true,
                true,
                true,
                default_model_pricing("mistral-large-latest"),
            ),
            preset_model(
                "mistral-small-latest",
                "Mistral Small",
                256_000,
                16_384,
                true,
                true,
                true,
                default_model_pricing("mistral-small-latest"),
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

pub(super) fn perplexity_preset() -> ProviderPreset {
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
                true,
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
                true,
                true,
                Some(ModelPricing::new(2.00, 8.00)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn xai_preset() -> ProviderPreset {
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

pub(super) fn fireworks_preset() -> ProviderPreset {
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
                true,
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

/// Last verified 2026-12-23 against `inference-docs.cerebras.ai/models/overview`,
/// the per-model pages it links, and `/support/deprecation`.
///
/// Limits are for paid tiers. The free tier allows about 64K context and 32K output.
pub(super) fn cerebras_preset() -> ProviderPreset {
    ProviderPreset {
        id: "cerebras".to_owned(),
        display_name: "Cerebras".to_owned(),
        description: "Wafer-scale ultra-fast inference for gpt-oss and Qwen models.".to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.cerebras.ai/v1".to_owned(),
        keychain_account: "provider:cerebras".to_owned(),
        api_key_env_hint: "CEREBRAS_API_KEY".to_owned(),
        docs_url: "https://inference-docs.cerebras.ai/openai".to_owned(),
        default_models: vec![
            preset_model(
                "gpt-oss-120b",
                "GPT-OSS 120B",
                131_072,
                40_960,
                false,
                true,
                true,
                Some(ModelPricing::new(0.35, 0.75)),
            ),
            preset_model(
                "qwen-3.8-27b",
                "Qwen 3.8 27B",
                131_072,
                40_960,
                true,
                true,
                true,
                Some(ModelPricing::new(0.99, 1.49)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn sambanova_preset() -> ProviderPreset {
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
                true,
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

pub(super) fn cohere_preset() -> ProviderPreset {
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

pub(super) fn github_models_preset() -> ProviderPreset {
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
                true,
                true,
                default_model_pricing("deepseek-r1").or(Some(ModelPricing::new(0.55, 2.19))),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn huggingface_preset() -> ProviderPreset {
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
                true,
                true,
                Some(ModelPricing::new(0.55, 2.19)),
            ),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn nvidia_nim_preset() -> ProviderPreset {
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
                true,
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

pub(super) fn hyperbolic_preset() -> ProviderPreset {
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
                true,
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

pub(super) fn nebius_preset() -> ProviderPreset {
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
                true,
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

pub(super) fn siliconflow_preset() -> ProviderPreset {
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
                true,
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

pub(super) fn novita_preset() -> ProviderPreset {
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
                true,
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
