//! Image-input support inferred from model names.
//!
//! A provider's own model listing is the best source, but it is only available after a refresh.
//! These rules are the last step for models that no listing has described yet, so that well-known
//! text-only models are recognized right after a restart.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::provider::ProviderKind;

/// Whether models of one provider accept images, by model id. Unknown models are absent.
pub type ModelVisionSupport = HashMap<String, bool>;

/// Image support reported by one provider, as saved across restarts.
///
/// `kind` and `base_url` name the server that answered. After the provider is pointed at another
/// server, the saved answers no longer apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedModelVision {
    pub kind: ProviderKind,
    pub base_url: String,
    pub models: ModelVisionSupport,
}

/// Returns whether the model named `model_id` accepts images, or `None` for unrecognized names.
///
/// `Some(false)` stops images from being sent, so the text-only lists hold only names that never
/// refer to a multimodal release. Ambiguous names (`llama3.2`, `qwen3`, `mistral-large`) are
/// deliberately left out, and an unknown model must never be blocked.
#[must_use]
pub fn vision_support_by_name(kind: ProviderKind, model_id: &str) -> Option<bool> {
    // `openai/gpt-4o` and `gpt-4o` are the same model.
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    if kind.is_local() {
        return open_family_vision(bare);
    }
    // Gateways use plain `gpt-4` as an alias for newer models, so it only counts as the original
    // text-only release where the name is OpenAI's own.
    if bare == "gpt-4" && kind != ProviderKind::OpenAiCompatible {
        return Some(false);
    }
    openai_vision(bare).or_else(|| open_family_vision(bare))
}

/// OpenAI model names. The first matching prefix wins.
fn openai_vision(bare: &str) -> Option<bool> {
    // `gpt-4-1106-vision-preview` shares the prefix of the text-only `gpt-4-1106-preview`.
    if bare.starts_with("gpt-4-") && bare.contains("vision") {
        return Some(true);
    }
    // Other `gpt-4-` names stay unknown: gateways write GPT-4.1 as `gpt-4-1`.
    const PREFIXES: &[(&str, bool)] = &[
        ("gpt-6", true),
        ("gpt-5", true),
        ("gpt-4.1", true),
        ("gpt-4o", true),
        ("chatgpt-4o", true),
        ("gpt-4-turbo", true),
        ("gpt-4-0", false),
        ("gpt-4-1106", false),
        ("gpt-4-32k", false),
        ("gpt-3.5", false),
        ("o1-mini", false),
        ("o1-preview", false),
        ("o1", true),
        ("o3-mini", false),
        ("o3", true),
        ("o4", true),
    ];
    PREFIXES
        .iter()
        .find(|(prefix, _)| bare.starts_with(prefix))
        .map(|&(_, vision)| vision)
}

/// Model families served by several vendors, gateways and local runtimes.
fn open_family_vision(bare: &str) -> Option<bool> {
    const VISION_NEEDLES: &[&str] = &[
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
    ];
    const VISION_PREFIXES: &[&str] = &[
        "claude-3",
        "claude-4",
        "claude-fable",
        "claude-sonnet-4",
        "claude-sonnet-5",
        "claude-opus-4",
        "claude-opus-5",
        "claude-haiku-4",
        "claude-haiku-5",
        "gemini-",
    ];
    const TEXT_ONLY_PREFIXES: &[&str] = &[
        "claude-2",
        "claude-instant",
        "codestral",
        "command-r",
        "deepseek-chat",
        "deepseek-coder",
        "deepseek-r1",
        "deepseek-reasoner",
        "deepseek-v3",
        "deepseek-v4-pro",
        "deepseek_v3",
        "gpt-oss",
        "llama-3.1",
        "llama-3.3",
        "llama-v3p1",
        "llama-v3p3",
        "llama3.1",
        "llama3.3",
        "llama3:",
        "meta-llama-3.1",
        "meta-llama-3.3",
        "mixtral",
        "qwen2.5-coder",
        "qwen-qwq",
        "qwq",
    ];
    // Vision markers win, so a multimodal derivative (`llama-3.1-...-vl`) is not misclassified.
    if VISION_NEEDLES.iter().any(|k| bare.contains(k))
        || VISION_PREFIXES.iter().any(|k| bare.starts_with(k))
    {
        Some(true)
    } else if bare == "llama3" || TEXT_ONLY_PREFIXES.iter().any(|k| bare.starts_with(k)) {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::builtin_model_catalog;

    #[test]
    fn gateway_names_are_unknown_unless_the_model_family_is_recognized() {
        let compat = |id| vision_support_by_name(ProviderKind::OpenAiCompatible, id);
        for id in [
            "deepseek-chat",
            "deepseek-ai/DeepSeek-R1",
            "deepseek-v4-pro",
            "meta-llama/Llama-3.3-70B-Instruct",
            "openai/gpt-oss-120b",
            "gpt-3.5-turbo",
            "gpt-4-0613",
            "gpt-4-32k",
        ] {
            assert_eq!(compat(id), Some(false), "{id}");
        }
        for id in [
            "gpt-4o",
            "pixtral-large",
            "nvidia/llama-3.1-nemotron-nano-vl-8b",
        ] {
            assert_eq!(compat(id), Some(true), "{id}");
        }
        for id in [
            "my-finetune",
            // Accepts images, unlike `deepseek-v4-pro`.
            "deepseek-flash",
            "deepseek-v4-flash",
            "mistral-large-latest",
            "qwen3-30b",
            "gpt-9",
            // Aliases and dashed spellings of newer GPT-4 models that accept images.
            "gpt-4",
            "gpt-4-1",
            "gpt-4-1-mini",
            "gpt-4-5-preview",
        ] {
            assert_eq!(compat(id), None, "{id}");
        }
    }

    #[test]
    fn openai_names_separate_text_only_releases_from_vision_models() {
        let openai = |id| vision_support_by_name(ProviderKind::OpenAi, id);
        for id in [
            "gpt-4",
            "gpt-4-0613",
            "gpt-4-0125-preview",
            "gpt-4-1106-preview",
            "o1-mini",
            "o3-mini",
        ] {
            assert_eq!(openai(id), Some(false), "{id}");
        }
        for id in [
            "gpt-4-vision-preview",
            "gpt-4-1106-vision-preview",
            "gpt-4.1",
            "gpt-4-turbo",
            "o3",
        ] {
            assert_eq!(openai(id), Some(true), "{id}");
        }
        assert_eq!(openai("gpt-4.5-preview"), None);
        assert_eq!(
            vision_support_by_name(ProviderKind::OpenRouter, "openai/gpt-4"),
            Some(false)
        );
    }

    #[test]
    fn local_names_are_unknown_unless_the_model_family_is_recognized() {
        let local = |id| vision_support_by_name(ProviderKind::Ollama, id);
        assert_eq!(local("llama3.3:70b"), Some(false));
        assert_eq!(local("llama3:latest"), Some(false));
        assert_eq!(local("llama3.2-vision:11b"), Some(true));
        assert_eq!(local("llama3.2:latest"), None);
        assert_eq!(local("my-custom-model:latest"), None);
    }

    #[test]
    fn name_rules_never_contradict_the_built_in_catalog() {
        for model in builtin_model_catalog() {
            let by_name = vision_support_by_name(model.provider_kind, &model.id);
            // An unknown local model is fine, because its images are sent. So is one that makes
            // pictures, because its endpoint refuses attached images itself.
            if by_name.is_some() || !(model.provider_kind.is_local() || model.supports_image_output)
            {
                assert_eq!(by_name, model.supports_vision, "{}", model.id);
            }
        }
    }
}
