//! Static model metadata tables and built-in fallback catalogs.

use shale_core::provider::{
    ModelInfo, ModelPricing, ProviderKind, builtin_model_catalog, default_model_pricing,
};

use crate::convert::bare_model;

/// Metadata inferred from a model id when the listing API omits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModelMeta {
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub vision: bool,
    pub reasoning: bool,
}

const fn meta(
    context_window: u32,
    max_output_tokens: u32,
    vision: bool,
    reasoning: bool,
) -> ModelMeta {
    ModelMeta {
        context_window,
        max_output_tokens,
        vision,
        reasoning,
    }
}

/// Returns `true` for OpenAI reasoning families (`o1`, `o3`, `o4-mini`, `gpt-5*`, `gpt-6*`).
#[must_use]
pub fn is_openai_reasoning_model(id: &str) -> bool {
    let id = bare_model(id);
    if id.starts_with("gpt-5") || id.starts_with("gpt-6") {
        return !id.contains("chat");
    }
    let mut chars = id.chars();
    chars.next() == Some('o') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// OpenAI metadata by id prefix.
pub(crate) fn openai_meta(id: &str) -> ModelMeta {
    let id = bare_model(id);
    let table: &[(&str, ModelMeta)] = &[
        ("gpt-6", meta(1_050_000, 128_000, true, true)),
        ("gpt-5", meta(400_000, 128_000, true, true)),
        ("gpt-4.1", meta(1_047_576, 32_768, true, false)),
        ("gpt-4o", meta(128_000, 16_384, true, false)),
        ("chatgpt-4o", meta(128_000, 16_384, true, false)),
        ("gpt-4-turbo", meta(128_000, 4_096, true, false)),
        ("gpt-4", meta(8_192, 8_192, false, false)),
        ("gpt-3.5", meta(16_385, 4_096, false, false)),
        ("o1-mini", meta(128_000, 65_536, false, true)),
        ("o1", meta(200_000, 100_000, true, true)),
        ("o3", meta(200_000, 100_000, true, true)),
        ("o4", meta(200_000, 100_000, true, true)),
    ];
    for (prefix, m) in table {
        if id.starts_with(prefix) {
            return *m;
        }
    }
    let reasoning = is_openai_reasoning_model(&id);
    meta(128_000, 4_096, false, reasoning)
}

/// Keeps OpenAI model ids supported by `/v1/chat/completions`.
///
/// Excludes non-chat modalities (embeddings, audio/TTS/ASR, image generation,
/// moderation, realtime, legacy completions) as well as Responses-API-only
/// model families (`*-pro`, `*-codex`, `*-deep-research`, `computer-use`) that
/// fail unconditionally on `/v1/chat/completions`.
pub(crate) fn is_openai_chat_model(id: &str) -> bool {
    let id = id.trim().to_ascii_lowercase();
    let chat_family =
        id.starts_with("gpt-") || id.starts_with("chatgpt-") || is_openai_reasoning_model(&id);
    const EXCLUDE: &[&str] = &[
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "moderation",
        "realtime",
        "audio",
        "transcribe",
        "image",
        "search-preview",
        "davinci",
        "babbage",
        "instruct",
        "codex",
        "deep-research",
        "computer-use",
    ];
    let is_responses_pro = id.split('-').any(|segment| segment == "pro");
    chat_family && !is_responses_pro && !EXCLUDE.iter().any(|x| id.contains(x))
}

/// Excludes obvious non-chat models (ASR, TTS, embeddings, image generation,
/// moderation, rerankers) from OpenAI-compatible model listings.
pub(crate) fn is_compat_chat_model(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const EXCLUDE: &[&str] = &[
        "whisper",
        "embed",
        "tts",
        "dall-e",
        "flux",
        "stable-diffusion",
        "moderation",
        "rerank",
        "transcribe",
        "realtime",
        "audio",
        "guard",
        "bge-",
        "e5-",
    ];
    !EXCLUDE.iter().any(|x| lower.contains(x))
}

/// Infers metadata for OpenAI-compatible models (Together, Groq, DeepSeek,
/// Mistral, vLLM, etc.), including non-OpenAI reasoning and vision families.
pub(crate) fn compat_meta(id: &str) -> ModelMeta {
    let bare = bare_model(id);
    let known_openai = bare.starts_with("gpt-")
        || bare.starts_with("chatgpt-")
        || is_openai_reasoning_model(&bare);
    if known_openai {
        return openai_meta(&bare);
    }

    let vision = [
        "vision",
        "pixtral",
        "-vl",
        "vl-",
        "llava",
        "gemma3",
        "gemma-3",
        "minicpm-v",
        "moondream",
        "llama-4",
    ]
    .iter()
    .any(|k| bare.contains(k))
        || bare.starts_with("claude-3")
        || bare.starts_with("claude-4")
        || bare.starts_with("claude-fable")
        || bare.starts_with("claude-sonnet-4")
        || bare.starts_with("claude-sonnet-5")
        || bare.starts_with("claude-opus-4")
        || bare.starts_with("claude-opus-5")
        || bare.starts_with("claude-haiku-4")
        || bare.starts_with("claude-haiku-5")
        || bare.starts_with("gemini-");

    let reasoning = [
        "deepseek-reasoner",
        "deepseek-r1",
        "-r1",
        "qwq",
        "qwen3",
        "qwen-3",
        "magistral",
        "gpt-oss",
        "grok-3-mini",
        "think",
    ]
    .iter()
    .any(|k| bare.contains(k))
        || (bare.starts_with("claude-") && anthropic_supports_thinking(&bare))
        || (bare.starts_with("gemini-") && gemini_supports_thinking(&bare));

    meta(128_000, 8_192, vision, reasoning)
}

/// Anthropic models that support extended thinking (3.7 and all 4.x+).
#[must_use]
pub fn anthropic_supports_thinking(id: &str) -> bool {
    let id = bare_model(id);
    if id.starts_with("claude-3-7") || id.starts_with("claude-3.7") {
        return true;
    }
    !(id.starts_with("claude-3") || id.starts_with("claude-2") || id.starts_with("claude-instant"))
}

/// Anthropic context window by family. Claude 5 and Fable are 1M; earlier models stay at 200K.
#[must_use]
pub fn anthropic_context_window(id: &str) -> u32 {
    let id = bare_model(id);
    if is_claude_5_family(&id) {
        1_000_000
    } else {
        200_000
    }
}

fn is_claude_5_family(id: &str) -> bool {
    id.starts_with("claude-fable")
        || id.starts_with("claude-opus-5")
        || id.starts_with("claude-sonnet-5")
        || id.starts_with("claude-haiku-5")
}

/// Anthropic maximum output tokens by family.
#[must_use]
pub fn anthropic_max_output(id: &str) -> u32 {
    let id = bare_model(id);
    if is_claude_5_family(&id) {
        128_000
    } else if id.starts_with("claude-opus-4-5") || id.starts_with("claude-opus-4.5") {
        64_000
    } else if id.starts_with("claude-opus-4") {
        32_000
    } else if id.starts_with("claude-sonnet-4")
        || id.starts_with("claude-3-7")
        || id.starts_with("claude-3.7")
        || id.starts_with("claude-haiku-4")
    {
        64_000
    } else {
        8_192
    }
}

/// Builds an Anthropic [`ModelInfo`] from id + display name.
pub(crate) fn anthropic_model(id: &str, display_name: &str) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        provider_kind: ProviderKind::Anthropic,
        display_name: if display_name.is_empty() {
            id.to_owned()
        } else {
            display_name.to_owned()
        },
        context_window: anthropic_context_window(id),
        max_output_tokens: anthropic_max_output(id),
        supports_vision: true,
        supports_tools: true,
        supports_reasoning: anthropic_supports_thinking(id),
        pricing: default_model_pricing(id),
    }
}

/// Built-in Anthropic catalog used when listing is unavailable.
///
/// This is the Anthropic slice of [`builtin_model_catalog`], so the picker and
/// the no-key fallback stay on the same current ids.
#[must_use]
pub fn anthropic_fallback_catalog() -> Vec<ModelInfo> {
    builtin_model_catalog()
        .into_iter()
        .filter(|model| model.provider_kind == ProviderKind::Anthropic)
        .collect()
}

/// Gemini models that support thinking.
#[must_use]
pub fn gemini_supports_thinking(id: &str) -> bool {
    let id = bare_model(id);
    id.starts_with("gemini-2.5")
        || id.starts_with("gemini-3")
        || id.starts_with("gemini-4")
        || id.contains("thinking")
}

/// Built-in Gemini catalog used when listing is unavailable.
///
/// This is the Google slice of [`builtin_model_catalog`].
#[must_use]
pub fn gemini_fallback_catalog() -> Vec<ModelInfo> {
    builtin_model_catalog()
        .into_iter()
        .filter(|model| model.provider_kind == ProviderKind::Google)
        .collect()
}

/// Heuristic capabilities for local (Ollama / LM Studio) model names.
pub(crate) fn local_model(kind: ProviderKind, id: &str, context_window: Option<u32>) -> ModelInfo {
    let lower = id.to_ascii_lowercase();
    let vision = [
        "llava",
        "vision",
        "-vl",
        "vl-",
        "gemma3",
        "minicpm-v",
        "moondream",
        "pixtral",
    ]
    .iter()
    .any(|k| lower.contains(k));
    let reasoning = [
        "deepseek-r1",
        "qwq",
        "qwen3",
        "gpt-oss",
        "magistral",
        "-r1",
        "think",
    ]
    .iter()
    .any(|k| lower.contains(k));
    ModelInfo {
        id: id.to_owned(),
        provider_kind: kind,
        display_name: id.to_owned(),
        context_window: context_window.unwrap_or(8_192),
        max_output_tokens: 4_096,
        supports_vision: vision,
        supports_tools: true,
        supports_reasoning: reasoning,
        pricing: Some(ModelPricing::free()),
    }
}

#[cfg(test)]
mod tests {
    use shale_core::DEFAULT_MODEL_ID;

    use super::{
        anthropic_fallback_catalog, anthropic_max_output, gemini_fallback_catalog,
        gemini_supports_thinking, is_openai_chat_model,
    };

    #[test]
    fn fallback_catalogs_include_the_default_model_and_are_priced() {
        let anthropic = anthropic_fallback_catalog();
        assert!(
            anthropic.iter().any(|model| model.id == DEFAULT_MODEL_ID),
            "default model {DEFAULT_MODEL_ID} missing from the Anthropic fallback"
        );
        for model in anthropic.iter().chain(gemini_fallback_catalog().iter()) {
            assert!(
                model.pricing.is_some(),
                "fallback model {} has no price",
                model.id
            );
        }
        assert_eq!(anthropic_max_output("claude-opus-5-5"), 128_000);
        assert_eq!(anthropic_max_output("claude-fable-5.2"), 128_000);
        assert_eq!(anthropic_max_output("claude-opus-4-20250514"), 32_000);
        assert_eq!(anthropic_max_output("claude-opus-4-5-20251101"), 64_000);
        assert!(gemini_supports_thinking("gemini-4-carbon"));
        assert!(
            gemini_fallback_catalog()
                .iter()
                .any(|model| model.id == "gemini-4-hydrogen")
        );
    }

    #[test]
    fn openai_chat_model_filter_keeps_chat_completions_models() {
        for model in [
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4o-2024-11-20",
            "chatgpt-4o-latest",
            "gpt-4.1",
            "gpt-4.1-mini",
            "gpt-4.1-nano",
            "gpt-4-turbo",
            "gpt-3.5-turbo",
            "o1",
            "o1-2024-12-17",
            "o1-mini",
            "o3",
            "o3-2025-04-16",
            "o3-mini",
            "o4-mini",
            "o4-mini-2025-04-16",
            "gpt-5",
            "gpt-5-mini",
            "gpt-5-nano",
            "gpt-5-chat-latest",
            "gpt-5.2",
            "gpt-6.2-sol",
            "GPT-4o-Mini",
        ] {
            assert!(
                is_openai_chat_model(model),
                "expected valid /v1/chat/completions model `{model}` to be kept"
            );
        }
    }

    #[test]
    fn openai_chat_model_filter_excludes_responses_only_and_non_chat_models() {
        for model in [
            // Responses-API-only `-pro` models (issue #130)
            "o1-pro",
            "o1-pro-2025-03-19",
            "o3-pro",
            "o3-pro-2025-06-10",
            "gpt-5-pro",
            "gpt-5-pro-2025-10-06",
            "gpt-5.2-pro",
            "GPT-5-PRO",
            // Responses-API-only `*-codex` models (issue #130)
            "gpt-5-codex",
            "gpt-5-codex-2025-09-15",
            "gpt-5.1-codex",
            "gpt-5.1-codex-mini",
            "gpt-5.1-codex-max",
            "gpt-5.2-codex",
            "codex-mini-latest",
            // Responses-API-only `*-deep-research` models (issue #130)
            "o3-deep-research",
            "o3-deep-research-2025-06-26",
            "o4-mini-deep-research",
            "o4-mini-deep-research-2025-06-26",
            // Responses-API-only computer-use models
            "computer-use-preview",
            "gpt-5-computer-use",
            // Non-chat modalities & legacy completions
            "text-embedding-3-large",
            "whisper-1",
            "tts-1-hd",
            "dall-e-3",
            "omni-moderation-latest",
            "gpt-4o-realtime-preview",
            "gpt-4o-audio-preview",
            "gpt-4o-transcribe",
            "gpt-image-1",
            "gpt-4o-search-preview",
            "davinci-002",
            "babbage-002",
            "gpt-3.5-turbo-instruct",
        ] {
            assert!(
                !is_openai_chat_model(model),
                "expected Responses-only or non-chat model `{model}` to be excluded"
            );
        }
    }
}
