//! Curated cloud, fast-inference, and AI gateway provider presets.

use shale_core::provider::{ModelPricing, ProviderKind, default_model_pricing};

use super::catalog::{PresetModelSpec, preset_model};
use super::{PresetCategory, ProviderPreset};

// ---------------------------------------------------------------------------
// Original 4 Cloud Presets (order and fields preserved 100% backward-compatible)
// ---------------------------------------------------------------------------

pub(super) fn groq_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "llama-3.3-70b-versatile",
                display_name: "Llama 3.3 70B Versatile",
                context_window: 128_000,
                max_output_tokens: 32_768,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.59, 0.79)),
            }),
            preset_model(PresetModelSpec {
                id: "llama-3.1-8b-instant",
                display_name: "Llama 3.1 8B Instant",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.05, 0.08)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-r1-distill-llama-70b",
                display_name: "DeepSeek R1 Distill Llama 70B",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.75, 0.99)),
            }),
            preset_model(PresetModelSpec {
                id: "qwen-qwq-32b",
                display_name: "Qwen QwQ 32B",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.29, 0.39)),
            }),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn deepseek_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "deepseek-chat",
                display_name: "DeepSeek Chat (V3)",
                context_window: 64_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: default_model_pricing("deepseek-chat")
                    .or(Some(ModelPricing::with_cached(0.27, 1.10, 0.07))),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-reasoner",
                display_name: "DeepSeek Reasoner (R1)",
                context_window: 64_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: default_model_pricing("deepseek-reasoner")
                    .or(Some(ModelPricing::with_cached(0.55, 2.19, 0.14))),
            }),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn together_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                display_name: "Llama 3.3 70B Instruct Turbo",
                context_window: 131_072,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.88, 0.88)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-R1",
                display_name: "DeepSeek R1",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(3.00, 7.00)),
            }),
            preset_model(PresetModelSpec {
                id: "Qwen/Qwen2.5-Coder-32B-Instruct",
                display_name: "Qwen 2.5 Coder 32B Instruct",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.80, 0.80)),
            }),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn mistral_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "mistral-large-latest",
                display_name: "Mistral Large",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: default_model_pricing("mistral-large-latest")
                    .or(Some(ModelPricing::new(2.00, 6.00))),
            }),
            preset_model(PresetModelSpec {
                id: "codestral-latest",
                display_name: "Codestral",
                context_window: 256_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: default_model_pricing("codestral-latest")
                    .or(Some(ModelPricing::new(0.30, 0.90))),
            }),
            preset_model(PresetModelSpec {
                id: "mistral-small-latest",
                display_name: "Mistral Small",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: false,
                pricing: default_model_pricing("mistral-small-latest")
                    .or(Some(ModelPricing::new(0.10, 0.30))),
            }),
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
            preset_model(PresetModelSpec {
                id: "sonar-pro",
                display_name: "Sonar Pro",
                context_window: 200_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(3.00, 15.00)),
            }),
            preset_model(PresetModelSpec {
                id: "sonar",
                display_name: "Sonar",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(1.00, 1.00)),
            }),
            preset_model(PresetModelSpec {
                id: "sonar-reasoning-pro",
                display_name: "Sonar Reasoning Pro",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(2.00, 8.00)),
            }),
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
            preset_model(PresetModelSpec {
                id: "grok-3",
                display_name: "Grok 3",
                context_window: 131_072,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(3.00, 15.00)),
            }),
            preset_model(PresetModelSpec {
                id: "grok-3-mini",
                display_name: "Grok 3 Mini",
                context_window: 131_072,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.30, 0.50)),
            }),
            preset_model(PresetModelSpec {
                id: "grok-2-vision-1212",
                display_name: "Grok 2 Vision",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: true,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(2.00, 10.00)),
            }),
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
            preset_model(PresetModelSpec {
                id: "accounts/fireworks/models/deepseek-r1",
                display_name: "DeepSeek R1 (Fireworks)",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(3.00, 8.00)),
            }),
            preset_model(PresetModelSpec {
                id: "accounts/fireworks/models/deepseek-v3",
                display_name: "DeepSeek V3 (Fireworks)",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.90, 0.90)),
            }),
            preset_model(PresetModelSpec {
                id: "accounts/fireworks/models/llama-v3p3-70b-instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 131_072,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.90, 0.90)),
            }),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
}

pub(super) fn cerebras_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "llama-3.3-70b",
                display_name: "Llama 3.3 70B",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.85, 1.20)),
            }),
            preset_model(PresetModelSpec {
                id: "llama3.1-8b",
                display_name: "Llama 3.1 8B",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.10, 0.10)),
            }),
            preset_model(PresetModelSpec {
                id: "qwen-3-32b",
                display_name: "Qwen 3 32B",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.40, 0.80)),
            }),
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
            preset_model(PresetModelSpec {
                id: "Meta-Llama-3.3-70B-Instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 131_072,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.60, 1.20)),
            }),
            preset_model(PresetModelSpec {
                id: "DeepSeek-R1",
                display_name: "DeepSeek R1",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(5.00, 7.00)),
            }),
            preset_model(PresetModelSpec {
                id: "Qwen2.5-Coder-32B-Instruct",
                display_name: "Qwen 2.5 Coder 32B Instruct",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.40, 0.80)),
            }),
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
            preset_model(PresetModelSpec {
                id: "command-a-03-2025",
                display_name: "Command A",
                context_window: 256_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(2.50, 10.00)),
            }),
            preset_model(PresetModelSpec {
                id: "command-r-plus-08-2024",
                display_name: "Command R+",
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(2.50, 10.00)),
            }),
            preset_model(PresetModelSpec {
                id: "command-r-08-2024",
                display_name: "Command R",
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.15, 0.60)),
            }),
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
            preset_model(PresetModelSpec { id: "gpt-4o", display_name: "GPT-4o (GitHub Models)", context_window: 128_000, max_output_tokens: 16_384, supports_vision: true, supports_tools: true, supports_reasoning: false, pricing: default_model_pricing("gpt-4o").or(Some(ModelPricing::new(2.50, 10.00))) }),
            preset_model(PresetModelSpec { id: "gpt-4o-mini", display_name: "GPT-4o Mini (GitHub Models)", context_window: 128_000, max_output_tokens: 16_384, supports_vision: true, supports_tools: true, supports_reasoning: false, pricing: default_model_pricing("gpt-4o-mini").or(Some(ModelPricing::new(0.15, 0.60))) }),
            preset_model(PresetModelSpec { id: "DeepSeek-R1", display_name: "DeepSeek R1 (GitHub Models)", context_window: 128_000, max_output_tokens: 16_384, supports_vision: false, supports_tools: false, supports_reasoning: true, pricing: default_model_pricing("deepseek-r1").or(Some(ModelPricing::new(0.55, 2.19))) }),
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
            preset_model(PresetModelSpec {
                id: "Qwen/Qwen2.5-72B-Instruct",
                display_name: "Qwen 2.5 72B Instruct",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.35, 0.40)),
            }),
            preset_model(PresetModelSpec {
                id: "meta-llama/Llama-3.3-70B-Instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.59, 0.79)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-R1",
                display_name: "DeepSeek R1",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.55, 2.19)),
            }),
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
            preset_model(PresetModelSpec {
                id: "meta/llama-3.3-70b-instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.60, 0.60)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-ai/deepseek-r1",
                display_name: "DeepSeek R1",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.55, 2.19)),
            }),
            preset_model(PresetModelSpec {
                id: "nvidia/llama-3.1-nemotron-70b-instruct",
                display_name: "Llama 3.1 Nemotron 70B",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.50, 0.50)),
            }),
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
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-R1",
                display_name: "DeepSeek R1",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(2.00, 2.00)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-V3",
                display_name: "DeepSeek V3",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.25, 0.25)),
            }),
            preset_model(PresetModelSpec {
                id: "meta-llama/Llama-3.3-70B-Instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.40, 0.40)),
            }),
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
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-R1",
                display_name: "DeepSeek R1",
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.80, 2.40)),
            }),
            preset_model(PresetModelSpec {
                id: "meta-llama/Llama-3.3-70B-Instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.13, 0.40)),
            }),
            preset_model(PresetModelSpec {
                id: "Qwen/Qwen2.5-Coder-32B-Instruct",
                display_name: "Qwen 2.5 Coder 32B Instruct",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.08, 0.24)),
            }),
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
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-V3",
                display_name: "DeepSeek V3",
                context_window: 64_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.27, 1.10)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek-ai/DeepSeek-R1",
                display_name: "DeepSeek R1",
                context_window: 64_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.55, 2.19)),
            }),
            preset_model(PresetModelSpec {
                id: "Qwen/Qwen2.5-72B-Instruct",
                display_name: "Qwen 2.5 72B Instruct",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.58, 0.58)),
            }),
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
            preset_model(PresetModelSpec {
                id: "deepseek/deepseek-r1",
                display_name: "DeepSeek R1",
                context_window: 64_000,
                max_output_tokens: 16_384,
                supports_vision: false,
                supports_tools: false,
                supports_reasoning: true,
                pricing: Some(ModelPricing::new(0.80, 2.40)),
            }),
            preset_model(PresetModelSpec {
                id: "deepseek/deepseek_v3",
                display_name: "DeepSeek V3",
                context_window: 64_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.39, 1.30)),
            }),
            preset_model(PresetModelSpec {
                id: "meta-llama/llama-3.3-70b-instruct",
                display_name: "Llama 3.3 70B Instruct",
                context_window: 131_072,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::new(0.39, 0.39)),
            }),
        ],
        category: PresetCategory::Cloud,
        requires_api_key: true,
        url_is_template: false,
    }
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
