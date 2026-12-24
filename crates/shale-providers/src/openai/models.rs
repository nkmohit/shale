//! Parsers for the model lists of OpenAI, OpenRouter and compatible servers.

use serde_json::{Map, Value};
use shale_core::ReplyPricing;
use shale_core::provider::{
    LongContextPricing, ModelInfo, ModelPricing, ProviderConfig, ProviderKind,
    default_model_pricing, is_image_generation_model,
};
use shale_core::vision::vision_support_by_name;

use crate::catalog::{
    compat_meta, image_model, is_compat_chat_model, is_openai_chat_model, local_model, openai_meta,
};

// ---------------------------------------------------------------------------
// Model-list parsers
// ---------------------------------------------------------------------------

pub(super) fn parse_openai_models(json: &Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models: Vec<ModelInfo> = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if is_image_generation_model(id) {
                return Some(image_model(ProviderKind::OpenAi, id, id));
            }
            if !is_openai_chat_model(id) {
                return None;
            }
            let m = openai_meta(id);
            let context_window = positive_u32_field(
                item,
                &["context_window", "context_length", "max_context_length"],
            )
            .unwrap_or(m.context_window);
            let max_output_tokens =
                positive_u32_field(item, &["max_completion_tokens", "max_output_tokens"])
                    .unwrap_or(m.max_output_tokens);
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: ProviderKind::OpenAi,
                display_name: id.to_owned(),
                context_window,
                max_output_tokens,
                supports_vision: vision_support_by_name(ProviderKind::OpenAi, id),
                supports_tools: true,
                supports_reasoning: m.reasoning,
                supports_image_output: false,
                pricing: default_model_pricing(id),
            })
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

pub(super) fn parse_openrouter_models(json: &Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let display_name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id)
                .to_owned();
            let fallback = compat_meta(id);
            let context_window = positive_u32_field(item, &["context_length", "context_window"])
                .unwrap_or(fallback.context_window);
            let max_output_tokens = item
                .get("top_provider")
                .and_then(|tp| {
                    positive_u32_field(tp, &["max_completion_tokens", "max_output_tokens"])
                })
                .or_else(|| {
                    positive_u32_field(item, &["max_completion_tokens", "max_output_tokens"])
                })
                .unwrap_or_else(|| fallback.max_output_tokens.min(context_window));
            let supports_vision = item
                .get("architecture")
                .and_then(|a| a.get("input_modalities"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")))
                })
                .or_else(|| vision_support_by_name(ProviderKind::OpenRouter, id));
            // Routers such as `openrouter/auto` list every modality they can reach but
            // are chat models.
            let supports_image_output = !id.starts_with("openrouter/")
                && item
                    .get("architecture")
                    .and_then(|a| a.get("output_modalities"))
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")))
                    });
            let supported_params = item.get("supported_parameters").and_then(Value::as_array);
            let supports_tools = supported_params
                .is_none_or(|arr| arr.iter().any(|p| p.as_str().is_some_and(|s| s == "tools")));
            let supports_reasoning = supported_params.is_some_and(|arr| {
                arr.iter().any(|p| {
                    p.as_str()
                        .is_some_and(|s| s == "reasoning" || s == "include_reasoning")
                })
            });
            // Replies store this price, so a paid model that is listed without one must not
            // get a guess from the built-in table.
            let pricing = parse_openrouter_pricing(item.get("pricing")).or_else(|| {
                default_model_pricing(id).filter(|rates| *rates == ModelPricing::free())
            });
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: ProviderKind::OpenRouter,
                display_name,
                context_window,
                max_output_tokens,
                supports_vision,
                supports_tools,
                supports_reasoning,
                supports_image_output,
                pricing,
            })
        })
        .collect()
}

/// Converts OpenRouter per-token USD pricing strings into per-million-token [`ModelPricing`].
///
/// Returns `None` for a model that also bills each request, because its token rates alone,
/// which can be zero, would show a cost that is too low.
pub(super) fn parse_openrouter_pricing(pricing: Option<&Value>) -> Option<ModelPricing> {
    let obj = pricing?.as_object()?;
    let parse_per_million = |rates: &Map<String, Value>, field: &str| -> Option<f64> {
        let val = rates.get(field)?;
        let per_token = match val {
            Value::String(s) => s.trim().parse::<f64>().ok()?,
            Value::Number(n) => n.as_f64()?,
            _ => return None,
        };
        if !per_token.is_finite() || per_token < 0.0 {
            return None;
        }
        Some(per_token * 1_000_000.0)
    };
    if parse_per_million(obj, "request").is_some_and(|fee| fee > 0.0) {
        return None;
    }
    let input = parse_per_million(obj, "prompt")?;
    let output = parse_per_million(obj, "completion")?;
    let cached = parse_per_million(obj, "input_cache_read");
    let cache_write = parse_per_million(obj, "input_cache_write");
    // Prompt-length tiers are `overrides` entries whose only condition is
    // `min_prompt_tokens` (an exclusive bound); omitted rates inherit the base ones.
    // OpenRouter asks clients to skip entries with conditions they do not recognize.
    // Prices in an entry use the keys of the base object, so any other key is such a
    // condition, for example a time-of-day window. `ModelPricing` holds one tier, so of
    // several the lowest threshold is kept.
    let long_context = obj
        .get("overrides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|entry| {
            entry
                .keys()
                .all(|key| key == "min_prompt_tokens" || obj.contains_key(key))
        })
        .filter_map(|entry| {
            Some(LongContextPricing {
                above_prompt_tokens: entry.get("min_prompt_tokens")?.as_u64()?,
                input_per_million_usd: parse_per_million(entry, "prompt").unwrap_or(input),
                output_per_million_usd: parse_per_million(entry, "completion").unwrap_or(output),
                cached_input_per_million_usd: parse_per_million(entry, "input_cache_read")
                    .or(cached),
                cache_write_input_per_million_usd: parse_per_million(entry, "input_cache_write")
                    .or(cache_write),
            })
        })
        .min_by_key(|tier| tier.above_prompt_tokens);
    Some(ModelPricing {
        input_per_million_usd: input,
        output_per_million_usd: output,
        cached_input_per_million_usd: cached,
        cache_write_input_per_million_usd: cache_write,
        long_context,
    })
}

pub(super) fn parse_ollama_v1_models(json: &Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() || id.to_ascii_lowercase().contains("embed") {
                return None;
            }
            Some(local_model(ProviderKind::Ollama, id, None))
        })
        .collect()
}

pub(super) fn positive_u32_field(item: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        item.get(*key)
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .and_then(|v| u32::try_from(v).ok())
    })
}

/// Parses the OpenAI-compatible model listing of `card`. Models of a local runtime are free
/// even when their ids match a hosted model in the price table (`DeepSeek-R1-Distill-Qwen-7B`).
pub(super) fn parse_compat_models(card: &ProviderConfig, json: &Value) -> Vec<ModelInfo> {
    let kind = card.kind;
    let items = if let Some(arr) = json.as_array() {
        arr
    } else if let Some(arr) = json.get("data").and_then(Value::as_array) {
        arr
    } else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            let display_name = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
            // Together labels image models with `type: "image"`; other servers only
            // give an id.
            let is_image = match item.get("type").and_then(Value::as_str) {
                Some(ty) if ty.eq_ignore_ascii_case("image") => true,
                Some(ty) if ty.eq_ignore_ascii_case("chat") => false,
                _ => is_image_generation_model(id),
            };
            if is_image && !id.is_empty() {
                return Some(image_model(kind, id, &display_name));
            }
            if id.is_empty() || !is_compat_chat_model(id) {
                return None;
            }
            if let Some(ty) = item.get("type").and_then(Value::as_str) {
                let is_mistral_model = item.get("object").and_then(Value::as_str) == Some("model")
                    && (ty.eq_ignore_ascii_case("base") || ty.eq_ignore_ascii_case("fine-tuned"));
                if !ty.eq_ignore_ascii_case("chat") && !is_mistral_model {
                    return None;
                }
            }
            let caps = item.get("capabilities").and_then(Value::as_object);
            if caps
                .and_then(|c| c.get("completion_chat"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                return None;
            }
            let m = compat_meta(id);
            let context_window = positive_u32_field(
                item,
                &["context_window", "context_length", "max_context_length"],
            )
            .unwrap_or(m.context_window);
            let max_output_tokens =
                positive_u32_field(item, &["max_completion_tokens", "max_output_tokens"])
                    .or_else(|| {
                        item.get("top_provider")
                            .and_then(|tp| positive_u32_field(tp, &["max_completion_tokens"]))
                    })
                    .unwrap_or_else(|| m.max_output_tokens.min(context_window));
            let supports_vision = caps
                .and_then(|c| c.get("vision"))
                .and_then(Value::as_bool)
                .or_else(|| vision_support_by_name(kind, id));
            let supports_tools = caps
                .and_then(|c| c.get("function_calling"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some(ModelInfo {
                id: id.to_owned(),
                provider_kind: kind,
                display_name,
                context_window,
                max_output_tokens,
                supports_vision,
                supports_tools,
                supports_reasoning: m.reasoning,
                supports_image_output: false,
                pricing: match card.reply_pricing(id, &[]) {
                    Some(ReplyPricing::Rates(rates)) => Some(rates),
                    Some(ReplyPricing::Unknown) => None,
                    None => default_model_pricing(id),
                },
            })
        })
        .collect()
}
