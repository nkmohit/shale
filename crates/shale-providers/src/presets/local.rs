//! Curated local loopback inference runtime presets.

use shale_core::provider::{ModelPricing, ProviderKind};

use super::catalog::{PresetModelSpec, preset_model, preset_model_for};
use super::{PresetCategory, ProviderPreset};

// ---------------------------------------------------------------------------
// Local Inference Runtime Presets (8 strict-loopback runtimes)
// ---------------------------------------------------------------------------

pub(super) fn ollama_preset() -> ProviderPreset {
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
                PresetModelSpec {
                    id: "qwen4:35b-a3b",
                    display_name: "Qwen 4 35B A3B",
                    context_window: 1_000_000,
                    max_output_tokens: 32_768,
                    supports_vision: true,
                    supports_tools: true,
                    supports_reasoning: true,
                    pricing: Some(ModelPricing::free()),
                },
            ),
            preset_model_for(
                ProviderKind::Ollama,
                PresetModelSpec {
                    id: "llama3.3:70b",
                    display_name: "Llama 3.3 70B",
                    context_window: 128_000,
                    max_output_tokens: 8_192,
                    supports_vision: false,
                    supports_tools: true,
                    supports_reasoning: false,
                    pricing: Some(ModelPricing::free()),
                },
            ),
            preset_model_for(
                ProviderKind::Ollama,
                PresetModelSpec {
                    id: "deepseek-r1:14b",
                    display_name: "DeepSeek R1 14B",
                    context_window: 64_000,
                    max_output_tokens: 8_192,
                    supports_vision: false,
                    supports_tools: false,
                    supports_reasoning: true,
                    pricing: Some(ModelPricing::free()),
                },
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn lm_studio_preset() -> ProviderPreset {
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
                PresetModelSpec {
                    id: "qwen2.5-coder-14b-instruct",
                    display_name: "Qwen 2.5 Coder 14B Instruct",
                    context_window: 32_768,
                    max_output_tokens: 8_192,
                    supports_vision: false,
                    supports_tools: true,
                    supports_reasoning: false,
                    pricing: Some(ModelPricing::free()),
                },
            ),
            preset_model_for(
                ProviderKind::LmStudio,
                PresetModelSpec {
                    id: "llama-3.3-70b-instruct",
                    display_name: "Llama 3.3 70B Instruct",
                    context_window: 128_000,
                    max_output_tokens: 8_192,
                    supports_vision: false,
                    supports_tools: true,
                    supports_reasoning: false,
                    pricing: Some(ModelPricing::free()),
                },
            ),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn llamacpp_preset() -> ProviderPreset {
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
        default_models: vec![preset_model(PresetModelSpec {
            id: "default",
            display_name: "Loaded GGUF Model",
            context_window: 32_768,
            max_output_tokens: 8_192,
            supports_vision: false,
            supports_tools: true,
            supports_reasoning: false,
            pricing: Some(ModelPricing::free()),
        })],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn vllm_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "meta-llama/Llama-3.3-70B-Instruct",
                display_name: "Llama 3.3 70B Instruct (vLLM)",
                context_window: 131_072,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::free()),
            }),
            preset_model(PresetModelSpec {
                id: "Qwen/Qwen2.5-Coder-32B-Instruct",
                display_name: "Qwen 2.5 Coder 32B Instruct (vLLM)",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::free()),
            }),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn jan_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "llama3.2-3b-instruct",
                display_name: "Llama 3.2 3B Instruct",
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::free()),
            }),
            preset_model(PresetModelSpec {
                id: "qwen2.5-7b-instruct",
                display_name: "Qwen 2.5 7B Instruct",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::free()),
            }),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn localai_preset() -> ProviderPreset {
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
        default_models: vec![preset_model(PresetModelSpec {
            id: "llama-3.2-3b-instruct",
            display_name: "Llama 3.2 3B Instruct (LocalAI)",
            context_window: 32_768,
            max_output_tokens: 8_192,
            supports_vision: false,
            supports_tools: true,
            supports_reasoning: false,
            pricing: Some(ModelPricing::free()),
        })],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn mlx_lm_preset() -> ProviderPreset {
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
            preset_model(PresetModelSpec {
                id: "mlx-community/Qwen2.5-Coder-14B-Instruct-4bit",
                display_name: "Qwen 2.5 Coder 14B (MLX 4-bit)",
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::free()),
            }),
            preset_model(PresetModelSpec {
                id: "mlx-community/Llama-3.3-70B-Instruct-4bit",
                display_name: "Llama 3.3 70B Instruct (MLX 4-bit)",
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: Some(ModelPricing::free()),
            }),
        ],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}

pub(super) fn koboldcpp_preset() -> ProviderPreset {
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
        default_models: vec![preset_model(PresetModelSpec { id: "koboldcpp-local", display_name: "Loaded KoboldCpp Model", context_window: 32_768, max_output_tokens: 4_096, supports_vision: false, supports_tools: false, supports_reasoning: false, pricing: Some(ModelPricing::free()) })],
        category: PresetCategory::Local,
        requires_api_key: false,
        url_is_template: false,
    }
}
