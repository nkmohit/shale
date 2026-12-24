//! Static model metadata tables and built-in fallback catalogs.

use shale_core::provider::{
    ModelInfo, ModelPricing, ProviderKind, builtin_model_catalog, default_model_pricing,
};
use shale_core::voice::AudioCapability;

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
        // Limits checked 2026-12-23 on https://developers.openai.com/api/docs/models/<id>.
        ("gpt-5.6", meta(1_050_000, 128_000, true, true)),
        ("gpt-5.5", meta(1_050_000, 128_000, true, true)),
        ("gpt-5.4-mini", meta(400_000, 128_000, true, true)),
        ("gpt-5.4-nano", meta(400_000, 128_000, true, true)),
        ("gpt-5.4", meta(1_050_000, 128_000, true, true)),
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
    let max_out = if reasoning { 65_536 } else { 16_384 };
    meta(128_000, max_out, false, reasoning)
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

/// Classifies speech models, which the chat filters above leave out because they
/// only work on `/audio/transcriptions` or `/audio/speech`.
///
/// Returns `None` for every other model, including chat models that accept or
/// produce audio inside `/chat/completions` or the realtime API.
#[must_use]
pub fn audio_model_capability(id: &str) -> Option<AudioCapability> {
    const TRANSCRIPTION: &[&str] = &["whisper", "transcribe", "parakeet", "-asr"];
    const SPEECH: &[&str] = &["tts", "kokoro", "orpheus", "piper"];

    let lower = id.trim().to_ascii_lowercase();
    let matches_any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if lower.contains("realtime") {
        None
    } else if matches_any(TRANSCRIPTION) {
        Some(AudioCapability::Transcription)
    } else if matches_any(SPEECH) {
        Some(AudioCapability::Speech)
    } else {
        None
    }
}

/// Returns `true` when `id` belongs to a model family known to emit inline
/// `<think>…</think>` reasoning blocks in text content (e.g. DeepSeek-R1,
/// DeepSeek-Reasoner, QwQ, Qwen3, `*-think*` models outside Claude/Gemini).
///
/// Claude and Gemini thinking variants (`claude-*:thinking`, `gemini-*-thinking-*`)
/// are excluded because they report reasoning via structured fields rather than
/// inline `<think>` tags.
pub(crate) fn emits_inline_think(id: &str) -> bool {
    let bare = bare_model(id);
    if bare.starts_with("claude-") || bare.starts_with("gemini-") {
        return false;
    }
    const INLINE_THINK_NEEDLES: &[&str] = &[
        "deepseek-reasoner",
        "deepseek-r1",
        "-r1",
        "qwq",
        "qwen3",
        "qwen-3",
        "think",
    ];
    INLINE_THINK_NEEDLES.iter().any(|k| bare.contains(k)) || bare.starts_with("r1-")
}

/// Returns `true` when the start of a response from `id` should be held back
/// because it may be reasoning that ends in `</think>` with the opening tag left
/// in the server's chat template (e.g. Qwen3 Thinking-2507, DeepSeek-R1-0528).
///
/// An answer without reasoning does not stream while it is held back, so the
/// name alone decides only for models that always reason. Models whose reasoning
/// can be switched off on the server (GLM-4.7, Kimi-K2.5, DeepSeek-V3.1,
/// Nemotron-3-Nano, hybrid Qwen3) and unrecognized ids such as custom served
/// aliases need `reasoning_requested`. Families that never use this format are
/// exempt even then, because the reasoning level stays set when the user
/// switches models.
pub(crate) fn uses_implicit_open_think(id: &str, reasoning_requested: bool) -> bool {
    let bare = bare_model(id);
    if always_reasons_inline(&bare) {
        return true;
    }
    reasoning_requested && !never_omits_open_think(&bare)
}

/// Think-tag models that reason in every response. `bare` is a [`bare_model`] id.
fn always_reasons_inline(bare: &str) -> bool {
    if reports_reasoning_separately(bare) || has_reasoning_disabled(bare) {
        return false;
    }
    [
        "think",
        "deepcoder",
        "deepseek-r1",
        "deepseek-reasoner",
        "qwq",
        "minimax-m2",
    ]
    .iter()
    .any(|k| bare.contains(k))
        || bare
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|segment| segment == "r1")
}

/// Hosted families that never put reasoning into the text, also under gateway
/// aliases such as `gpt-5-thinking`. `bare` is a [`bare_model`] id.
fn reports_reasoning_separately(bare: &str) -> bool {
    ["gpt-", "chatgpt-", "claude-", "gemini-", "grok-"]
        .iter()
        .any(|prefix| bare.starts_with(prefix))
        || is_openai_reasoning_model(bare)
}

/// Returns `true` for served names such as `qwen3-8b-nothink`.
fn has_reasoning_disabled(bare: &str) -> bool {
    ["no-think", "nothink", "no_think", "non-think", "nonthink"]
        .iter()
        .any(|k| bare.contains(k))
}

/// Model families that never stream a lone `</think>`: they do not reason, or
/// they report reasoning in another format. `bare` is a [`bare_model`] id.
fn never_omits_open_think(bare: &str) -> bool {
    const PLAIN_PREFIXES: &[&str] = &[
        "llama",
        "meta-llama",
        "codellama",
        "mistral",
        "mixtral",
        "ministral",
        "codestral",
        "devstral",
        "magistral",
        "pixtral",
        "gemma",
        "phi",
        "qwen2",
        "command-",
        "deepseek-chat",
    ];
    // The 2507 update split Qwen3 into Thinking and Instruct models, and some
    // hosts drop `Instruct` from the id (`qwen3-235b-a22b-2507`).
    let is_qwen3_instruct = bare.starts_with("qwen3") && bare.contains("2507");
    reports_reasoning_separately(bare)
        || is_qwen3_instruct
        || has_reasoning_disabled(bare)
        || bare.contains("instruct")
        || bare.contains("coder")
        || (PLAIN_PREFIXES.iter().any(|p| bare.starts_with(p)) && !bare.contains("nemotron"))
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

    let reasoning = emits_inline_think(&bare)
        || ["magistral", "gpt-oss", "grok-3-mini"]
            .iter()
            .any(|k| bare.contains(k))
        || (bare.starts_with("claude-") && anthropic_supports_thinking(&bare))
        || (bare.starts_with("gemini-") && gemini_supports_thinking(&bare));

    if bare.starts_with("claude-") {
        return meta(
            anthropic_context_window(&bare),
            anthropic_max_output(&bare),
            vision,
            reasoning,
        );
    }
    if bare.starts_with("gemini-") {
        return meta(1_048_576, gemini_max_output(&bare), vision, reasoning);
    }

    meta(128_000, 16_384, vision, reasoning)
}

/// Extended thinking wire protocol supported by an Anthropic model family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicThinkingMode {
    /// Model does not support extended thinking (Claude 2 / 3 / 3.5 / Instant).
    None,
    /// Legacy extended thinking (`thinking: { "type": "enabled", "budget_tokens": ... }`).
    /// Used by Claude 3.7 and Claude 4.0–4.5 families.
    Budget,
    /// Adaptive thinking (`thinking: { "type": "adaptive", "display": "summarized" }`
    /// paired with `output_config: { "effort": ... }`).
    /// Used by Claude 4.6+, 5.x, Fable, and future Claude families.
    Adaptive,
}

/// Wire-level reasoning and sampling capabilities for an Anthropic model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicModelCapabilities {
    /// Extended thinking wire format supported by the model.
    pub thinking_mode: AnthropicThinkingMode,
    /// Whether `temperature` and `top_p` sampling parameters are accepted by the API
    /// when thinking is not active. Claude 4.7+, 5.x, and Fable reject sampling
    /// parameters altogether, whereas Claude 4.6 and earlier families accept them
    /// when thinking is off.
    pub allows_sampling_params: bool,
    /// Effort levels accepted in `output_config.effort` for adaptive models.
    pub effort_levels: &'static [&'static str],
}

const ADAPTIVE_EFFORT_LEVELS: &[&str] = &["low", "medium", "high"];

const ANTHROPIC_CAPS_NONE: AnthropicModelCapabilities = AnthropicModelCapabilities {
    thinking_mode: AnthropicThinkingMode::None,
    allows_sampling_params: true,
    effort_levels: &[],
};

const ANTHROPIC_CAPS_BUDGET: AnthropicModelCapabilities = AnthropicModelCapabilities {
    thinking_mode: AnthropicThinkingMode::Budget,
    allows_sampling_params: true,
    effort_levels: &[],
};

/// Adaptive thinking models that still accept `temperature` and `top_p` when thinking is off
/// (Claude 4.6 family).
const ANTHROPIC_CAPS_ADAPTIVE_WITH_SAMPLING: AnthropicModelCapabilities =
    AnthropicModelCapabilities {
        thinking_mode: AnthropicThinkingMode::Adaptive,
        allows_sampling_params: true,
        effort_levels: ADAPTIVE_EFFORT_LEVELS,
    };

/// Adaptive thinking models that reject `temperature` and `top_p` altogether
/// (Claude 4.7+, 5.x, Fable).
const ANTHROPIC_CAPS_ADAPTIVE: AnthropicModelCapabilities = AnthropicModelCapabilities {
    thinking_mode: AnthropicThinkingMode::Adaptive,
    allows_sampling_params: false,
    effort_levels: ADAPTIVE_EFFORT_LEVELS,
};

fn is_claude_3_7(id: &str) -> bool {
    for prefix in ["claude-3-7", "claude-3.7"] {
        if let Some(rest) = id.strip_prefix(prefix) {
            return rest.is_empty() || !rest.as_bytes()[0].is_ascii_digit();
        }
    }
    false
}

/// Parses the minor version of a Claude 4.x model id (`claude-{opus,sonnet,haiku}-4*`).
///
/// - Bare `claude-opus-4` or date-stamped `claude-opus-4-20250514` maps to `Some(0)`.
/// - Explicit minor versions (`-1`, `.5`, `-6`, `-10`, etc.) parse the full numeric segment
///   so `-1` never matches `-10`..`-19`.
/// - Returns `None` for non-4.x ids (e.g. `claude-opus-40`, `claude-opus-5-5`).
fn claude_4_minor_version(id: &str) -> Option<u32> {
    for prefix in ["claude-opus-4", "claude-sonnet-4", "claude-haiku-4"] {
        if let Some(rest) = id.strip_prefix(prefix) {
            if rest.is_empty() {
                return Some(0);
            }
            let after_sep = rest.strip_prefix('-').or_else(|| rest.strip_prefix('.'))?;
            let digits: &str = after_sep
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("");
            if digits.is_empty() {
                return None;
            }
            // An 8-digit YYYYMMDD snapshot suffix directly after `-4-` denotes 4.0.
            if digits.len() == 8 {
                return Some(0);
            }
            return digits.parse::<u32>().ok();
        }
    }
    None
}

/// Returns wire-level thinking, sampling, and effort capabilities for an Anthropic model id.
///
/// Only known adaptive Claude families (4.6+, 5.x, Fable) are classified as adaptive.
/// Unknown or non-`claude-` model ids (such as custom proxy or Bedrock/Vertex ids) fall back
/// to conservative capabilities that preserve `temperature`/`top_p` and rely on the bounded
/// 400 retry loop if the upstream server rejects any parameter.
#[must_use]
pub fn anthropic_capabilities(id: &str) -> AnthropicModelCapabilities {
    let id = bare_model(id);
    if is_claude_3_7(&id) {
        return ANTHROPIC_CAPS_BUDGET;
    }
    if id.starts_with("claude-3") || id.starts_with("claude-2") || id.starts_with("claude-instant")
    {
        return ANTHROPIC_CAPS_NONE;
    }
    if let Some(minor) = claude_4_minor_version(&id) {
        return match minor {
            0..=5 => ANTHROPIC_CAPS_BUDGET,
            6 => ANTHROPIC_CAPS_ADAPTIVE_WITH_SAMPLING,
            _ => ANTHROPIC_CAPS_ADAPTIVE,
        };
    }
    if is_claude_5_family(&id) {
        return ANTHROPIC_CAPS_ADAPTIVE;
    }
    ANTHROPIC_CAPS_NONE
}

/// Anthropic models that support extended thinking (3.7 and all 4.x+).
#[must_use]
pub fn anthropic_supports_thinking(id: &str) -> bool {
    anthropic_capabilities(id).thinking_mode != AnthropicThinkingMode::None
}

/// Anthropic context window by family.
///
/// Claude 4.6+, 5.x, Fable, and Mythos support 1M context; Claude 2.0/Instant are 100K;
/// other earlier families stay at 200K.
#[must_use]
pub fn anthropic_context_window(id: &str) -> u32 {
    let id = bare_model(id);
    if is_claude_5_family(&id)
        || id.starts_with("claude-mythos-5")
        || claude_4_minor_version(&id).is_some_and(|minor| minor >= 6)
    {
        1_000_000
    } else if id.starts_with("claude-2.0") || id.starts_with("claude-instant") {
        100_000
    } else {
        200_000
    }
}

/// Whether Anthropic's server-side `web_search` tool accepts this model
/// (Claude 4.5 and later).
#[must_use]
pub(crate) fn anthropic_supports_web_search(id: &str) -> bool {
    let id = bare_model(id);
    is_claude_5_family(&id) || claude_4_minor_version(&id).is_some_and(|minor| minor >= 5)
}

fn is_claude_5_family(id: &str) -> bool {
    id.starts_with("claude-fable")
        || id.starts_with("claude-opus-5")
        || id.starts_with("claude-sonnet-5")
        || id.starts_with("claude-haiku-5")
}

/// Generous default output limit for unrecognized / future Anthropic models
/// when `/v1/models` has not reported a model-specific limit.
const DEFAULT_UNKNOWN_ANTHROPIC_MAX_OUTPUT: u32 = 64_000;

/// Anthropic maximum output tokens by family.
///
/// - Claude 5.x, Fable, Mythos, Opus 4.6+ (including 4.6, 4.7, 4.8), and Sonnet 4.6+: 128,000.
/// - Claude Opus 4.5, Sonnet 4.0 to 4.5, Haiku 4.x, and Claude 3.7: 64,000.
/// - Claude Opus 4.0 and 4.1: 32,000.
/// - Legacy Claude 3.5: 8,192.
/// - Legacy Claude 3.0, 2.x, and Instant: 4,096.
/// - Unknown / future models: generous 64,000 default rather than truncating at 8K.
#[must_use]
pub fn anthropic_max_output(id: &str) -> u32 {
    let id = bare_model(id);
    if is_claude_5_family(&id) || id.starts_with("claude-mythos-5") {
        128_000
    } else if id.starts_with("claude-opus-4") {
        match claude_4_minor_version(&id) {
            Some(0..=1) => 32_000,
            Some(2..=5) => 64_000,
            Some(_) => 128_000,
            None => DEFAULT_UNKNOWN_ANTHROPIC_MAX_OUTPUT,
        }
    } else if id.starts_with("claude-sonnet-4")
        && claude_4_minor_version(&id).is_some_and(|minor| minor >= 6)
    {
        128_000
    } else if id.starts_with("claude-sonnet-4")
        || id.starts_with("claude-haiku-4")
        || is_claude_3_7(&id)
    {
        64_000
    } else if id.starts_with("claude-3-5") || id.starts_with("claude-3.5") {
        8_192
    } else if id.starts_with("claude-3")
        || id.starts_with("claude-2")
        || id.starts_with("claude-instant")
    {
        4_096
    } else {
        DEFAULT_UNKNOWN_ANTHROPIC_MAX_OUTPUT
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

/// Major version `N` of a `gemini-N…` id, such as 3 for `gemini-3.8-flash`.
///
/// Returns `None` for ids without a leading version, such as `gemini-flash-latest`.
fn gemini_major_version(id: &str) -> Option<u32> {
    let id = bare_model(id);
    let version = id.strip_prefix("gemini-")?;
    let digits_end = version
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(version.len());
    version[..digits_end].parse().ok()
}

/// Whether a model follows the Gemini 3 API contract: `thinkingLevel` instead of
/// `thinkingBudget`, and a required `thoughtSignature` on replayed function calls.
///
/// This compares the version so that later generations are included by default.
pub(crate) fn is_gemini_3_or_newer(id: &str) -> bool {
    gemini_major_version(id).is_some_and(|major| major >= 3)
}

/// Gemini models that support thinking.
#[must_use]
pub fn gemini_supports_thinking(id: &str) -> bool {
    let bare = bare_model(id);
    bare.starts_with("gemini-2.5") || is_gemini_3_or_newer(id) || bare.contains("thinking")
}

/// Gemini maximum output tokens by family when `/models` omits `outputTokenLimit`.
#[must_use]
pub fn gemini_max_output(id: &str) -> u32 {
    let id = bare_model(id);
    if id.starts_with("gemini-1.0") {
        2_048
    } else if id.starts_with("gemini-1.5") || id.starts_with("gemini-2.0") {
        8_192
    } else {
        65_536
    }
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
        AnthropicThinkingMode, anthropic_capabilities, anthropic_context_window,
        anthropic_fallback_catalog, anthropic_max_output, anthropic_supports_thinking, compat_meta,
        emits_inline_think, gemini_fallback_catalog, gemini_supports_thinking,
        is_gemini_3_or_newer, is_openai_chat_model,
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
        assert_eq!(anthropic_max_output("claude-mythos-5-2"), 128_000);
        assert_eq!(anthropic_context_window("claude-mythos-5-2"), 1_000_000);
        assert_eq!(anthropic_max_output("claude-opus-4-8"), 128_000);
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
    fn gemini_generation_is_read_from_the_major_version() {
        for model in [
            "gemini-3-pro",
            "gemini-3.8-flash",
            shale_core::provider::DEFAULT_GOOGLE_MODEL_ID,
            "google/gemini-4-carbon",
            "models/gemini-4-neon",
            "gemini-5",
            "gemini-10-future",
        ] {
            assert!(is_gemini_3_or_newer(model), "{model}");
            assert!(gemini_supports_thinking(model), "{model}");
        }
        for model in [
            "gemini-1.5-pro",
            "gemini-2.0-flash",
            "gemini-2.5-pro",
            "gemini-flash-latest",
            "gemini-",
            "gemma-3-27b-it",
        ] {
            assert!(!is_gemini_3_or_newer(model), "{model}");
        }
        assert!(gemini_supports_thinking("gemini-2.5-pro"));
        assert!(gemini_supports_thinking("gemini-2.0-flash-thinking-exp"));
        assert!(!gemini_supports_thinking("gemini-2.0-flash"));
        assert!(!gemini_supports_thinking("gemini-flash-latest"));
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

    #[test]
    fn anthropic_capability_table_classifies_families() {
        for adaptive_no_sampling in [
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-4.8",
            "claude-opus-4-10",
            "claude-sonnet-4.10",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "anthropic/claude-opus-5.5",
        ] {
            let caps = anthropic_capabilities(adaptive_no_sampling);
            assert_eq!(
                caps.thinking_mode,
                AnthropicThinkingMode::Adaptive,
                "{adaptive_no_sampling}"
            );
            assert!(!caps.allows_sampling_params, "{adaptive_no_sampling}");
            assert_eq!(
                caps.effort_levels,
                &["low", "medium", "high"],
                "{adaptive_no_sampling}"
            );
            assert!(
                anthropic_supports_thinking(adaptive_no_sampling),
                "{adaptive_no_sampling}"
            );
        }

        for adaptive_with_sampling in [
            "claude-opus-4-6",
            "claude-opus-4.6",
            "claude-sonnet-4-6",
            "claude-sonnet-4-6-20260115",
            "claude-haiku-4-6",
        ] {
            let caps = anthropic_capabilities(adaptive_with_sampling);
            assert_eq!(
                caps.thinking_mode,
                AnthropicThinkingMode::Adaptive,
                "{adaptive_with_sampling}"
            );
            assert!(caps.allows_sampling_params, "{adaptive_with_sampling}");
            assert_eq!(
                caps.effort_levels,
                &["low", "medium", "high"],
                "{adaptive_with_sampling}"
            );
            assert!(
                anthropic_supports_thinking(adaptive_with_sampling),
                "{adaptive_with_sampling}"
            );
        }

        for budget in [
            "claude-3-7-sonnet-20250219",
            "claude-3.7-sonnet",
            "claude-sonnet-4-20250514",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-5",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-20250514",
            "claude-opus-4-1-20250805",
            "claude-opus-4-5-20251101",
        ] {
            let caps = anthropic_capabilities(budget);
            assert_eq!(
                caps.thinking_mode,
                AnthropicThinkingMode::Budget,
                "{budget}"
            );
            assert!(caps.allows_sampling_params, "{budget}");
            assert!(caps.effort_levels.is_empty(), "{budget}");
            assert!(anthropic_supports_thinking(budget), "{budget}");
        }

        for legacy_or_unknown in [
            "claude-3-5-sonnet-20241022",
            "claude-3-5-haiku-20241022",
            "claude-3-opus-20240229",
            "claude-2.1",
            "claude-instant-1.2",
            "my-custom-proxy-model",
            "deepseek-v3",
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            "claude-custom-preview",
        ] {
            let caps = anthropic_capabilities(legacy_or_unknown);
            assert_eq!(
                caps.thinking_mode,
                AnthropicThinkingMode::None,
                "{legacy_or_unknown}"
            );
            assert!(caps.allows_sampling_params, "{legacy_or_unknown}");
            assert!(caps.effort_levels.is_empty(), "{legacy_or_unknown}");
            assert!(
                !anthropic_supports_thinking(legacy_or_unknown),
                "{legacy_or_unknown}"
            );
        }
    }

    #[test]
    fn emits_inline_think_excludes_claude_and_gemini_thinking_variants() {
        for inline in [
            "deepseek/deepseek-r1",
            "deepseek/deepseek-r1:free",
            "deepseek/deepseek-reasoner",
            "deepseek-ai/DeepSeek-R1-Distill-Qwen-32B",
            "qwen/qwq-32b",
            "qwen/qwen3-235b-a22b",
            "qwen-3-32b",
            "moonshotai/kimi-k2-thinking",
            "perplexity/r1-1776",
        ] {
            assert!(emits_inline_think(inline), "{inline}");
            assert!(compat_meta(inline).reasoning, "compat_meta({inline})");
        }

        for structured_or_non_think in [
            "openai/gpt-4.1",
            "openai/o3",
            "anthropic/claude-sonnet-4",
            "anthropic/claude-3.7-sonnet:thinking",
            "google/gemini-2.5-pro",
            "google/gemini-2.0-flash-thinking-exp",
            "meta-llama/llama-3.3-70b-instruct",
        ] {
            assert!(
                !emits_inline_think(structured_or_non_think),
                "{structured_or_non_think}"
            );
        }

        // Structured thinking variants are still marked as reasoning in compat_meta.
        assert!(compat_meta("anthropic/claude-3.7-sonnet:thinking").reasoning);
        assert!(compat_meta("google/gemini-2.0-flash-thinking-exp").reasoning);
    }

    #[test]
    fn audio_models_have_a_capability_and_stay_out_of_the_chat_catalog() {
        use shale_core::voice::AudioCapability::{Speech, Transcription};

        for (id, capability) in [
            ("whisper-1", Transcription),
            ("gpt-4o-mini-transcribe", Transcription),
            ("whisper-large-v3-turbo", Transcription),
            ("gpt-4o-mini-tts", Speech),
            ("TTS-1-HD", Speech),
        ] {
            assert_eq!(super::audio_model_capability(id), Some(capability), "{id}");
            assert!(!is_openai_chat_model(id), "{id}");
            assert!(!super::is_compat_chat_model(id), "{id}");
        }
        for id in ["gpt-4o", "gpt-4o-audio-preview", "gpt-realtime-whisper", ""] {
            assert_eq!(super::audio_model_capability(id), None, "{id}");
        }
    }

    #[test]
    fn anthropic_max_output_and_context_window_cover_current_and_future_families() {
        use super::{anthropic_context_window, compat_meta, gemini_max_output, openai_meta};

        // Claude 5.x, Fable, Opus 4.6-4.8+, and Sonnet 4.6 all get 128K output and 1M context.
        for model in [
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-fable-6-1",
            "anthropic/claude-opus-5-5",
            "claude-opus-4-6",
            "claude-opus-4.6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-4.8",
            "claude-opus-4-10",
            "claude-sonnet-4-6",
            "claude-sonnet-4.6",
            "anthropic/claude-sonnet-4.6",
        ] {
            assert_eq!(anthropic_max_output(model), 128_000, "{model}");
            assert_eq!(anthropic_context_window(model), 1_000_000, "{model}");
        }

        // Opus 4.5, Sonnet 4.0 to 4.5, Haiku 4.x, and Claude 3.7 get 64K output.
        for model in [
            "claude-opus-4-5",
            "claude-opus-4-5-20251101",
            "claude-opus-4.5",
            "claude-sonnet-4-20250514",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5-20251001",
            "claude-3-7-sonnet-20250219",
            "claude-3.7-sonnet",
        ] {
            assert_eq!(anthropic_max_output(model), 64_000, "{model}");
        }
        assert_eq!(
            anthropic_context_window("claude-sonnet-4-5-20250929"),
            200_000
        );

        // Opus 4.0 and 4.1 stay at 32K.
        for model in [
            "claude-opus-4",
            "claude-opus-4-20250514",
            "claude-opus-4-1-20250805",
        ] {
            assert_eq!(anthropic_max_output(model), 32_000, "{model}");
            assert_eq!(anthropic_context_window(model), 200_000, "{model}");
        }

        // Legacy Claude 3.5 -> 8K; Claude 3.0 / 2.x / Instant -> 4K.
        assert_eq!(anthropic_max_output("claude-3-5-sonnet-20241022"), 8_192);
        assert_eq!(anthropic_max_output("claude-3.5-haiku"), 8_192);
        assert_eq!(anthropic_max_output("claude-3-opus-20240229"), 4_096);
        assert_eq!(anthropic_max_output("claude-2.1"), 4_096);
        assert_eq!(anthropic_max_output("claude-instant-1.2"), 4_096);
        assert_eq!(anthropic_context_window("claude-2.0"), 100_000);
        assert_eq!(anthropic_context_window("claude-instant-1.2"), 100_000);

        // Unknown / future models default to generous 64K rather than 8K.
        for future in [
            "claude-opus-6",
            "claude-sonnet-6-0",
            "claude-nova-1",
            "my-custom-anthropic-model",
        ] {
            assert_eq!(anthropic_max_output(future), 64_000, "{future}");
        }

        // Gemini family limits.
        assert_eq!(gemini_max_output("gemini-4-carbon"), 65_536);
        assert_eq!(gemini_max_output("gemini-3-pro"), 65_536);
        assert_eq!(gemini_max_output("gemini-2.5-pro"), 65_536);
        assert_eq!(gemini_max_output("gemini-5-future"), 65_536);
        assert_eq!(gemini_max_output("gemini-2.0-flash"), 8_192);
        assert_eq!(gemini_max_output("gemini-1.5-pro"), 8_192);
        assert_eq!(gemini_max_output("gemini-1.0-pro"), 2_048);

        // OpenAI and compat family limits.
        assert_eq!(openai_meta("gpt-6.2-sol").max_output_tokens, 128_000);
        assert_eq!(openai_meta("gpt-5").max_output_tokens, 128_000);
        for (model, context_window) in [
            ("gpt-5.6-sol", 1_050_000),
            ("gpt-5.6-terra", 1_050_000),
            ("gpt-5.6-luna", 1_050_000),
            ("gpt-5.5", 1_050_000),
            ("openai/gpt-5.5-pro", 1_050_000),
            ("gpt-5.4", 1_050_000),
            ("gpt-5.4-2026-03-05", 1_050_000),
            ("gpt-5.4-pro", 1_050_000),
            ("gpt-5.4-mini", 400_000),
            ("gpt-5.4-nano", 400_000),
            ("gpt-5.2", 400_000),
            ("gpt-5", 400_000),
        ] {
            let model_meta = openai_meta(model);
            assert_eq!(model_meta.context_window, context_window, "{model}");
            assert_eq!(model_meta.max_output_tokens, 128_000, "{model}");
        }
        assert_eq!(openai_meta("o3").max_output_tokens, 100_000);
        assert_eq!(openai_meta("o5-preview").max_output_tokens, 65_536);
        assert_eq!(openai_meta("gpt-7-chat").max_output_tokens, 16_384);

        let claude_compat = compat_meta("anthropic/claude-opus-5-5");
        assert_eq!(claude_compat.context_window, 1_000_000);
        assert_eq!(claude_compat.max_output_tokens, 128_000);
        let gemini_compat = compat_meta("google/gemini-4-carbon");
        assert_eq!(gemini_compat.max_output_tokens, 65_536);
    }
}
