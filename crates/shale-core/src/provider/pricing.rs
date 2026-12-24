//! Price rates and what a reply or a picture costs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::ProviderKind;
use super::price_table::{LongContextMultipliers, default_model_pricing_at, matches_pricing_row};
use super::usage::TokenUsage;

/// Per-million-token rates that replace a model's base rates for the whole request,
/// output included, once its prompt is longer than a threshold.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LongContextPricing {
    /// The tier applies to prompts with strictly more input tokens than this,
    /// counting cache reads and writes.
    pub above_prompt_tokens: u64,
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_per_million_usd: Option<f64>,
}

/// Per-million-token pricing for a model in USD.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_per_million_usd: Option<f64>,
    /// Higher rates for long prompts, for models priced by prompt length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextPricing>,
}

impl ModelPricing {
    /// Constructs standard input/output pricing without distinct cache rates.
    #[must_use]
    pub const fn new(input_per_million_usd: f64, output_per_million_usd: f64) -> Self {
        Self {
            input_per_million_usd,
            output_per_million_usd,
            cached_input_per_million_usd: None,
            cache_write_input_per_million_usd: None,
            long_context: None,
        }
    }

    /// Constructs pricing including a discounted cached-input token rate.
    #[must_use]
    pub const fn with_cached(
        input_per_million_usd: f64,
        output_per_million_usd: f64,
        cached_input_per_million_usd: f64,
    ) -> Self {
        Self {
            input_per_million_usd,
            output_per_million_usd,
            cached_input_per_million_usd: Some(cached_input_per_million_usd),
            cache_write_input_per_million_usd: None,
            long_context: None,
        }
    }

    /// Constructs pricing including both cached-read and cache-write input token rates.
    #[must_use]
    pub const fn with_cache_rates(
        input_per_million_usd: f64,
        output_per_million_usd: f64,
        cached_input_per_million_usd: f64,
        cache_write_input_per_million_usd: f64,
    ) -> Self {
        Self {
            input_per_million_usd,
            output_per_million_usd,
            cached_input_per_million_usd: Some(cached_input_per_million_usd),
            cache_write_input_per_million_usd: Some(cache_write_input_per_million_usd),
            long_context: None,
        }
    }

    /// Zero-cost pricing for local inference models.
    #[must_use]
    pub const fn free() -> Self {
        Self::new(0.0, 0.0)
    }

    /// Estimates the USD cost of one request with the given [`TokenUsage`].
    ///
    /// `input_tokens` represents total input tokens inclusive of cached reads
    /// (`cached_tokens`) and cache writes (`cache_creation_tokens`). When
    /// `cached_input_per_million_usd` is configured, `cached_tokens` (clamped
    /// to `input_tokens`) are billed at the cached-read rate. When
    /// `cache_write_input_per_million_usd` is configured, `cache_creation_tokens`
    /// (clamped to the remaining input tokens) are billed at the cache-write rate.
    /// Any remaining input tokens are billed at `input_per_million_usd`.
    /// `output_tokens` represent total billed output tokens (including reasoning
    /// tokens where billed as output).
    ///
    /// When `input_tokens` exceeds the [`Self::long_context`] threshold, that
    /// tier's rates apply to every token instead. The tier depends on a single
    /// request's prompt, so do not pass usage summed over several requests; use
    /// [`Self::estimate_turn_cost_usd`] for that.
    #[must_use]
    pub fn estimate_cost_usd(&self, usage: &TokenUsage) -> f64 {
        self.estimate_turn_cost_usd(usage, 1)
    }

    /// Estimates the USD cost of a turn whose `usage` is the sum over
    /// `request_count` requests, such as the rounds of a tool loop.
    ///
    /// Only the sum is known, so the [`Self::long_context`] tier is chosen from
    /// the average prompt. Comparing the sum itself would bill many short
    /// prompts at long-prompt rates.
    #[must_use]
    pub fn estimate_turn_cost_usd(&self, usage: &TokenUsage, request_count: u64) -> f64 {
        let rates = self.rates_for_prompt(usage.input_tokens.div_ceil(request_count.max(1)));
        let mut remaining = usage.input_tokens;
        let cached_cost = match rates.cached_input_per_million_usd {
            Some(cached_rate) if usage.cached_tokens > 0 => {
                let cached = usage.cached_tokens.min(remaining);
                remaining = remaining.saturating_sub(cached);
                cached as f64 * cached_rate
            }
            _ => 0.0,
        };
        let cache_write_cost = match rates.cache_write_input_per_million_usd {
            Some(write_rate) if usage.cache_creation_tokens > 0 => {
                let written = usage.cache_creation_tokens.min(remaining);
                remaining = remaining.saturating_sub(written);
                written as f64 * write_rate
            }
            _ => 0.0,
        };
        let uncached_cost = remaining as f64 * rates.input_per_million_usd;
        let input_cost = (uncached_cost + cached_cost + cache_write_cost) / 1_000_000.0;
        let output_cost = (usage.output_tokens as f64 * rates.output_per_million_usd) / 1_000_000.0;
        input_cost + output_cost
    }

    /// Returns the flat rates that bill a request with `prompt_tokens` of input.
    fn rates_for_prompt(&self, prompt_tokens: u64) -> Self {
        match self.long_context {
            Some(long) if prompt_tokens > long.above_prompt_tokens => Self {
                input_per_million_usd: long.input_per_million_usd,
                output_per_million_usd: long.output_per_million_usd,
                cached_input_per_million_usd: long.cached_input_per_million_usd,
                cache_write_input_per_million_usd: long.cache_write_input_per_million_usd,
                long_context: None,
            },
            _ => Self {
                long_context: None,
                ..*self
            },
        }
    }

    /// Adds a long-context tier whose rates are multiples of the base rates.
    pub(super) fn with_long_context_multipliers(mut self, tier: LongContextMultipliers) -> Self {
        self.long_context = Some(LongContextPricing {
            above_prompt_tokens: tier.above_prompt_tokens,
            input_per_million_usd: self.input_per_million_usd * tier.input,
            output_per_million_usd: self.output_per_million_usd * tier.output,
            cached_input_per_million_usd: self
                .cached_input_per_million_usd
                .map(|rate| rate * tier.input),
            cache_write_input_per_million_usd: self
                .cache_write_input_per_million_usd
                .map(|rate| rate * tier.input),
        });
        self
    }
}

/// Returns the built-in pricing for a model on a specific provider at `at`: free for
/// local providers, otherwise [`default_model_pricing_at`].
#[must_use]
pub fn pricing_for_model_at(
    provider: ProviderKind,
    model_id: &str,
    at: DateTime<Utc>,
) -> Option<ModelPricing> {
    if provider.is_local() {
        return Some(ModelPricing::free());
    }
    default_model_pricing_at(model_id, at)
}

/// Estimates the USD cost of one request for a specific provider and model,
/// returning `Some(0.0)` for local providers.
///
/// Applies the rates in effect now, which suits an upcoming request. Price recorded
/// usage with [`estimate_cost_for_model_at`] so its cost does not change later.
#[must_use]
pub fn estimate_cost_for_model(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
) -> Option<f64> {
    estimate_cost_for_model_at(provider, model_id, usage, Utc::now())
}

/// [`estimate_cost_for_model`] with the rates that were in effect at `at`, the time of
/// the request.
#[must_use]
pub fn estimate_cost_for_model_at(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    at: DateTime<Utc>,
) -> Option<f64> {
    pricing_for_model_at(provider, model_id, at).map(|p| p.estimate_cost_usd(usage))
}

/// Returns `true` when `model_id` names a known image-generation family.
///
/// Model listings carry the capability explicitly in
/// [`ModelInfo::supports_image_output`]. This id check fills it in for APIs that
/// do not report modalities, and covers a saved model whose listing has not been
/// refreshed in this session.
#[must_use]
pub fn is_image_generation_model(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    if bare.starts_with("gemini-") {
        return bare.contains("-image") || bare.contains("nano-banana");
    }
    const PREFIXES: &[&str] = &[
        "gpt-image",
        "chatgpt-image",
        "dall-e",
        "imagen-",
        "flux",
        "stable-diffusion",
        "sdxl",
        "seedream",
        "qwen-image",
    ];
    PREFIXES.iter().any(|prefix| bare.starts_with(prefix))
}

/// Published USD price of one generated image at the model's default size and
/// quality, for models that are sold per image.
///
/// The Gemini rows are the 1K prices, checked 2026-12-24 against
/// <https://aistudio.google.com/docs/pricing>. 1K is the size the API uses when a
/// request names none, and Shale names none. The `dall-e-*` rows are historical: OpenAI
/// has shut those models down, and compatible servers may still report the ids.
///
/// `gpt-image-*` models are absent because OpenAI bills them by output token.
#[must_use]
pub fn default_image_price_usd(model_id: &str) -> Option<f64> {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    const TABLE: &[(&str, f64)] = &[
        ("dall-e-3", 0.04),
        ("dall-e-2", 0.02),
        ("gemini-nano-banana-3", 0.0336),
        ("gemini-nano-banana-2.1", 0.0336),
        ("gemini-3.1-flash-lite-image", 0.0336),
        ("gemini-3.1-flash-image", 0.067),
        ("gemini-3-pro-image", 0.134),
        ("gemini-2.5-flash-image", 0.039),
    ];
    TABLE
        .iter()
        .find(|(prefix, _)| matches_pricing_row(bare, prefix))
        .map(|&(_, usd)| usd)
}

/// Price in USD of the next picture from `model_id`, to show before it is requested.
///
/// Returns a price only when the provider's own current price list names one for the size
/// and quality that Shale asks for, so a caller must show `None` as unknown:
///
/// - Google sells pictures at a fixed price per size.
/// - OpenAI bills output tokens. Shale leaves size and quality to the model, and OpenAI
///   states that the token count then depends on the picture.
/// - Resellers and compatible servers set their own prices.
#[must_use]
pub fn next_image_price_usd(provider: ProviderKind, model_id: &str) -> Option<f64> {
    if provider.is_local() {
        return Some(0.0);
    }
    (provider == ProviderKind::Google)
        .then(|| default_image_price_usd(model_id))
        .flatten()
}

/// [`estimate_cost_with_images_at`] at the current rates.
#[must_use]
pub fn estimate_cost_with_images(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    image_count: u64,
) -> Option<f64> {
    estimate_cost_with_images_at(provider, model_id, usage, image_count, Utc::now())
}

/// Estimates the USD cost of a request made at `at` that returned `image_count` images.
///
/// Models sold per image cost `image_count` times the image price, plus their
/// input and thinking tokens at the text rate. The output tokens that stand for
/// the image itself are already covered by the image price. `gpt-image-*` models
/// are billed by the tokens they report. Returns `None` when neither price is
/// known, so the request counts as unpriced instead of `$0.00`.
#[must_use]
pub fn estimate_cost_with_images_at(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    image_count: u64,
    at: DateTime<Utc>,
) -> Option<f64> {
    if image_count == 0 || provider.is_local() {
        return estimate_cost_for_model_at(provider, model_id, usage, at);
    }
    if let Some(per_image) = default_image_price_usd(model_id) {
        let text_usage = TokenUsage {
            output_tokens: usage.reasoning_tokens,
            ..*usage
        };
        let text_cost = default_model_pricing_at(model_id, at)
            .map_or(0.0, |p| p.estimate_cost_usd(&text_usage));
        return Some(per_image * image_count as f64 + text_cost);
    }
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    (bare.starts_with("gpt-image") && usage.output_tokens > 0)
        .then(|| estimate_cost_for_model_at(provider, model_id, usage, at))
        .flatten()
}
