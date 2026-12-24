//! The model list of the API.

use serde::Deserialize;
use shale_core::provider::{
    ModelInfo, ProviderKind, default_model_pricing, is_image_generation_model,
};

use crate::catalog::{gemini_max_output, gemini_supports_thinking};

// ---------------------------------------------------------------------------
// Wire deserialization & SSE decoder
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiModelsPage {
    #[serde(default)]
    pub(super) models: Vec<GeminiModelItem>,
    #[serde(default)]
    pub(super) next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiModelItem {
    pub(super) name: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    input_token_limit: Option<u32>,
    #[serde(default)]
    output_token_limit: Option<u32>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
    #[serde(default)]
    thinking: Option<bool>,
}

pub(super) fn map_gemini_model(item: GeminiModelItem) -> Option<ModelInfo> {
    let id = item.name.trim().trim_start_matches("models/");
    if id.is_empty() {
        return None;
    }
    let supports_gen = item
        .supported_generation_methods
        .iter()
        .any(|m| m == "generateContent");
    if !supports_gen {
        return None;
    }
    let lower = id.to_ascii_lowercase();
    if !lower.starts_with("gemini-") {
        return None;
    }
    const EXCLUDE: &[&str] = &[
        "embedding",
        "aqa",
        "imagen",
        "veo",
        "-tts",
        "live",
        "native-audio",
        "robotics",
        "computer-use",
    ];
    if EXCLUDE.iter().any(|x| lower.contains(x)) {
        return None;
    }
    let image_output = is_image_generation_model(id);
    let display_name = item
        .display_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| id.to_owned());
    Some(ModelInfo {
        id: id.to_owned(),
        provider_kind: ProviderKind::Google,
        display_name,
        context_window: item
            .input_token_limit
            .filter(|&n| n > 0)
            .unwrap_or(1_048_576),
        max_output_tokens: item
            .output_token_limit
            .filter(|&n| n > 0)
            .unwrap_or_else(|| gemini_max_output(id)),
        supports_vision: Some(true),
        supports_tools: !lower.starts_with("gemma-") && !image_output,
        supports_reasoning: item
            .thinking
            .unwrap_or_else(|| gemini_supports_thinking(id)),
        supports_image_output: image_output,
        pricing: default_model_pricing(id),
    })
}
