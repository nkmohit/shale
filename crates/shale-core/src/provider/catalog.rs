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

#[allow(clippy::too_many_arguments)]
fn curated_model(
    id: &str,
    provider_kind: ProviderKind,
    display_name: &str,
    context_window: u32,
    max_output_tokens: u32,
    supports_vision: bool,
    supports_tools: bool,
    supports_reasoning: bool,
) -> ModelInfo {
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
        curated_model(
            DEFAULT_MODEL_ID,
            ProviderKind::Anthropic,
            "Claude Opus 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "claude-sonnet-5-5",
            ProviderKind::Anthropic,
            "Claude Sonnet 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_ANTHROPIC_FAST_MODEL_ID,
            ProviderKind::Anthropic,
            "Claude Haiku 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "claude-fable-5-2",
            ProviderKind::Anthropic,
            "Claude Fable 5.2",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "gpt-6.3-astra",
            ProviderKind::OpenAi,
            "GPT-6.3 Astra",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_OPENAI_MODEL_ID,
            ProviderKind::OpenAi,
            "GPT-6.2 Sol",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_QUICK_ASK_MODEL_ID,
            ProviderKind::OpenAi,
            "GPT-6 Luna",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "gpt-image-2.6-flare",
            ProviderKind::OpenAi,
            "GPT Image 2.6 Flare",
            32_000,
            8_192,
            false,
            false,
            false,
        ),
        curated_model(
            "gemini-4-carbon",
            ProviderKind::Google,
            "Gemini 4 Carbon",
            1_048_576,
            65_536,
            true,
            true,
            true,
        ),
        curated_model(
            "gemini-4-neon",
            ProviderKind::Google,
            "Gemini 4 Neon",
            1_048_576,
            65_536,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_GOOGLE_MODEL_ID,
            ProviderKind::Google,
            "Gemini 4 Hydrogen",
            1_048_576,
            65_536,
            true,
            true,
            true,
        ),
        curated_model(
            "gemini-nano-banana-3",
            ProviderKind::Google,
            "Gemini Nano Banana 3",
            65_536,
            32_768,
            true,
            false,
            false,
        ),
        curated_model(
            "anthropic/claude-opus-5.5",
            ProviderKind::OpenRouter,
            "Claude Opus 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "openai/gpt-6.2-sol",
            ProviderKind::OpenRouter,
            "GPT-6.2 Sol",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "google/gemini-4-neon",
            ProviderKind::OpenRouter,
            "Gemini 4 Neon",
            1_048_576,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_LOCAL_MODEL_ID,
            ProviderKind::Ollama,
            "Qwen 4 35B A3B (Local)",
            1_000_000,
            32_768,
            true,
            true,
            true,
        ),
    ]
}
