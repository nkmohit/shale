//! Static model metadata tables and built-in fallback catalogs.

use shale_core::provider::{ModelInfo, ModelPricing, ProviderKind, default_model_pricing};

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

/// Returns `true` for OpenAI reasoning families (`o1`, `o3`, `o4-mini`, `gpt-5*`).
#[must_use]
pub fn is_openai_reasoning_model(id: &str) -> bool {
    let id = bare_model(id);
    if id.starts_with("gpt-5") {
        return !id.contains("chat");
    }
    let mut chars = id.chars();
    chars.next() == Some('o') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// OpenAI metadata by id prefix.
pub(crate) fn openai_meta(id: &str) -> ModelMeta {
    let id = bare_model(id);
    let table: &[(&str, ModelMeta)] = &[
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

/// Keeps OpenAI chat-capable model ids.
pub(crate) fn is_openai_chat_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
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
    ];
    chat_family && !EXCLUDE.iter().any(|x| id.contains(x))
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
        || bare.starts_with("claude-sonnet-4")
        || bare.starts_with("claude-opus-4")
        || bare.starts_with("claude-haiku-4")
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

/// Anthropic maximum output tokens by family.
#[must_use]
pub fn anthropic_max_output(id: &str) -> u32 {
    let id = bare_model(id);
    if id.starts_with("claude-opus-4-5") {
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

/// Anthropic fallback catalog `(id, display name)`.
const ANTHROPIC_FALLBACK: &[(&str, &str)] = &[
    ("claude-opus-4-1-20250805", "Claude Opus 4.1"),
    ("claude-opus-4-20250514", "Claude Opus 4"),
    ("claude-sonnet-4-5-20250929", "Claude Sonnet 4.5"),
    ("claude-sonnet-4-20250514", "Claude Sonnet 4"),
    ("claude-3-7-sonnet-20250219", "Claude Sonnet 3.7"),
    ("claude-haiku-4-5-20251001", "Claude Haiku 4.5"),
    ("claude-3-5-haiku-20241022", "Claude Haiku 3.5"),
];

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
        context_window: 200_000,
        max_output_tokens: anthropic_max_output(id),
        supports_vision: true,
        supports_tools: true,
        supports_reasoning: anthropic_supports_thinking(id),
        pricing: default_model_pricing(id),
    }
}

/// Built-in Anthropic catalog used when listing is unavailable.
#[must_use]
pub fn anthropic_fallback_catalog() -> Vec<ModelInfo> {
    ANTHROPIC_FALLBACK
        .iter()
        .map(|(id, name)| anthropic_model(id, name))
        .collect()
}

/// Gemini models that support thinking.
#[must_use]
pub fn gemini_supports_thinking(id: &str) -> bool {
    let id = bare_model(id);
    id.starts_with("gemini-2.5") || id.starts_with("gemini-3") || id.contains("thinking")
}

/// Built-in Gemini catalog used when listing is unavailable.
#[must_use]
pub fn gemini_fallback_catalog() -> Vec<ModelInfo> {
    [
        ("gemini-2.5-pro", "Gemini 2.5 Pro", 65_536),
        ("gemini-2.5-flash", "Gemini 2.5 Flash", 65_536),
        ("gemini-2.5-flash-lite", "Gemini 2.5 Flash-Lite", 65_536),
        ("gemini-2.0-flash", "Gemini 2.0 Flash", 8_192),
    ]
    .iter()
    .map(|(id, name, out)| ModelInfo {
        id: (*id).to_owned(),
        provider_kind: ProviderKind::Google,
        display_name: (*name).to_owned(),
        context_window: 1_048_576,
        max_output_tokens: *out,
        supports_vision: true,
        supports_tools: true,
        supports_reasoning: gemini_supports_thinking(id),
        pricing: default_model_pricing(id),
    })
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
