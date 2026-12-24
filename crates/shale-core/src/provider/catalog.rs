//! The built-in list of models and the default model of each provider.

use super::price_table::default_model_pricing;
use super::pricing::{ModelPricing, is_image_generation_model};
use super::{ModelInfo, ProviderKind};

/// Fresh-install model. Anthropic's models overview (December 2026) recommends
/// Claude Opus 5.5 for most workloads.
pub const DEFAULT_MODEL_ID: &str = "claude-opus-5-5";

/// Everyday OpenAI model (`developers.openai.com` GPT-6.2 Sol, December 2026).
pub const DEFAULT_OPENAI_MODEL_ID: &str = "gpt-6.2-sol";

/// Everyday Gemini model. Google's latest-models page says to start with Hydrogen.
pub const DEFAULT_GOOGLE_MODEL_ID: &str = "gemini-4-hydrogen";

/// Current Ollama library tag for Qwen 4 (`ollama.com/library/qwen4`, December 2026).
pub const DEFAULT_LOCAL_MODEL_ID: &str = "qwen4:35b-a3b";

/// Small, high-volume OpenAI model used as the Quick Ask default.
pub const DEFAULT_QUICK_ASK_MODEL_ID: &str = "gpt-6-luna";

/// Low-cost Anthropic model for background work such as "Fast model" auto-titles
/// (Anthropic models overview, December 2026).
pub const DEFAULT_ANTHROPIC_FAST_MODEL_ID: &str = "claude-haiku-5-5";

/// Low-cost OpenAI model for background work. Shared with Quick Ask.
pub const DEFAULT_OPENAI_FAST_MODEL_ID: &str = DEFAULT_QUICK_ASK_MODEL_ID;

/// Low-cost Gemini model for background work. Google routes the deprecated
/// `gemini-2.5-flash` to this id (Gemini models page, December 2026).
pub const DEFAULT_GOOGLE_FAST_MODEL_ID: &str = "gemini-3.5-flash-lite";

/// One row of the built-in catalog.
struct CuratedModelSpec<'a> {
    id: &'a str,
    provider_kind: ProviderKind,
    display_name: &'a str,
    context_window: u32,
    max_output_tokens: u32,
    supports_vision: bool,
    supports_tools: bool,
    supports_reasoning: bool,
}

fn curated_model(spec: CuratedModelSpec<'_>) -> ModelInfo {
    let CuratedModelSpec {
        id,
        provider_kind,
        display_name,
        context_window,
        max_output_tokens,
        supports_vision,
        supports_tools,
        supports_reasoning,
    } = spec;
    ModelInfo {
        id: id.to_owned(),
        provider_kind,
        display_name: display_name.to_owned(),
        context_window,
        max_output_tokens,
        supports_vision: Some(supports_vision),
        supports_tools,
        supports_reasoning,
        supports_image_output: is_image_generation_model(id),
        pricing: default_model_pricing(id)
            .or_else(|| provider_kind.is_local().then(ModelPricing::free)),
    }
}

/// Returns a curated built-in catalog of current models across providers.
///
/// Ids and limits are the December 2026 public model pages:
/// Anthropic models overview, OpenAI model docs, Gemini model docs, the
/// OpenRouter models API, and the Ollama library. Live `/models` listings
/// replace this table once a provider key is configured.
#[must_use]
pub fn builtin_model_catalog() -> Vec<ModelInfo> {
    vec![
        curated_model(CuratedModelSpec {
            id: DEFAULT_MODEL_ID,
            provider_kind: ProviderKind::Anthropic,
            display_name: "Claude Opus 5.5",
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "claude-sonnet-5-5",
            provider_kind: ProviderKind::Anthropic,
            display_name: "Claude Sonnet 5.5",
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: DEFAULT_ANTHROPIC_FAST_MODEL_ID,
            provider_kind: ProviderKind::Anthropic,
            display_name: "Claude Haiku 5.5",
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "claude-fable-5-2",
            provider_kind: ProviderKind::Anthropic,
            display_name: "Claude Fable 5.2",
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "gpt-6.3-astra",
            provider_kind: ProviderKind::OpenAi,
            display_name: "GPT-6.3 Astra",
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: DEFAULT_OPENAI_MODEL_ID,
            provider_kind: ProviderKind::OpenAi,
            display_name: "GPT-6.2 Sol",
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: DEFAULT_QUICK_ASK_MODEL_ID,
            provider_kind: ProviderKind::OpenAi,
            display_name: "GPT-6 Luna",
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "gpt-image-2.6-flare",
            provider_kind: ProviderKind::OpenAi,
            display_name: "GPT Image 2.6 Flare",
            context_window: 32_000,
            max_output_tokens: 8_192,
            supports_vision: false,
            supports_tools: false,
            supports_reasoning: false,
        }),
        curated_model(CuratedModelSpec {
            id: "gemini-4-carbon",
            provider_kind: ProviderKind::Google,
            display_name: "Gemini 4 Carbon",
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "gemini-4-neon",
            provider_kind: ProviderKind::Google,
            display_name: "Gemini 4 Neon",
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: DEFAULT_GOOGLE_MODEL_ID,
            provider_kind: ProviderKind::Google,
            display_name: "Gemini 4 Hydrogen",
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "gemini-nano-banana-3",
            provider_kind: ProviderKind::Google,
            display_name: "Gemini Nano Banana 3",
            context_window: 65_536,
            max_output_tokens: 32_768,
            supports_vision: true,
            supports_tools: false,
            supports_reasoning: false,
        }),
        curated_model(CuratedModelSpec {
            id: "anthropic/claude-opus-5.5",
            provider_kind: ProviderKind::OpenRouter,
            display_name: "Claude Opus 5.5",
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "openai/gpt-6.2-sol",
            provider_kind: ProviderKind::OpenRouter,
            display_name: "GPT-6.2 Sol",
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: "google/gemini-4-neon",
            provider_kind: ProviderKind::OpenRouter,
            display_name: "Gemini 4 Neon",
            context_window: 1_048_576,
            max_output_tokens: 128_000,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
        curated_model(CuratedModelSpec {
            id: DEFAULT_LOCAL_MODEL_ID,
            provider_kind: ProviderKind::Ollama,
            display_name: "Qwen 4 35B A3B (Local)",
            context_window: 1_000_000,
            max_output_tokens: 32_768,
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: true,
        }),
    ]
}
