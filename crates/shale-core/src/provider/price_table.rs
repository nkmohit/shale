//! Published prices per model, with the dates on which they change.

use chrono::{DateTime, Utc};

use super::pricing::ModelPricing;

/// Looks up built-in default pricing for major OpenAI, Anthropic, Google, DeepSeek,
/// and Mistral models. Strips provider prefixes such as `"openai/"` or `"anthropic/"`
/// (common on OpenRouter) before matching, and treats explicit local runtime prefixes
/// (`"ollama/"`, `"lmstudio/"`, `"lm-studio/"`, `"local/"`) as zero-cost.
///
/// OpenRouter's `:free` variants (e.g. `deepseek/deepseek-r1:free`) are zero-cost too.
/// Any other `:tag` resolves to its base model.
///
/// Bare open-weight model ids (e.g. `llama-3.3-70b-versatile`, `qwen-qwq-32b`) are
/// NOT assumed free here because cloud providers (Groq, Cerebras, OpenRouter, etc.)
/// bill for them; local providers (`Ollama`, `LmStudio`) are priced at `$0.00` by
/// [`estimate_cost_for_model`] via [`ProviderKind::is_local`].
///
/// Returns the rates in effect now. Use [`default_model_pricing_at`] for usage recorded
/// at another time.
#[must_use]
pub fn default_model_pricing(model_id: &str) -> Option<ModelPricing> {
    default_model_pricing_at(model_id, Utc::now())
}

fn has_local_runtime_prefix(lower: &str) -> bool {
    lower.starts_with("ollama/")
        || lower.starts_with("lmstudio/")
        || lower.starts_with("lm-studio/")
        || lower.starts_with("local/")
        || lower == "ollama"
        || lower == "lmstudio"
        || lower == "lm-studio"
}

/// Returns `true` for ids that cost nothing whatever their base model charges: explicit
/// local runtime prefixes and OpenRouter's `:free` variants.
///
/// Checked before any price row or scheduled change, because `matches_model_prefix`
/// accepts `:` as a delimiter and would bill a `:free` variant at its base model's rates.
fn is_zero_cost_id(lower: &str) -> bool {
    has_local_runtime_prefix(lower) || lower.ends_with(":free")
}

/// [`default_model_pricing`] with the rates that were in effect at `at`.
#[must_use]
pub fn default_model_pricing_at(model_id: &str, at: DateTime<Utc>) -> Option<ModelPricing> {
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    if is_zero_cost_id(&lower) {
        return Some(ModelPricing::free());
    }
    if let Some(changed) = scheduled_model_pricing_at(&lower, at) {
        return Some(changed);
    }

    let normalized = lower.rsplit('/').next().unwrap_or(&lower);
    if is_unpriced_resale_id(&lower, normalized) {
        return None;
    }

    // Order more-specific prefixes before general prefixes.
    const TABLE: &[(&str, ModelPricing)] = &[
        // OpenAI image models: text input and image output token rates. The image
        // request sends text only, so the image-input rate never applies.
        ("gpt-image-1-mini", ModelPricing::new(2.00, 8.00)),
        ("gpt-image-1.5", ModelPricing::new(5.00, 32.00)),
        ("gpt-image-1", ModelPricing::new(5.00, 40.00)),
        ("gpt-image-2", ModelPricing::new(5.00, 30.00)),
        // Gemini image models: text rates only. Images are priced per image by
        // `default_image_price_usd`.
        ("gemini-nano-banana-3", ModelPricing::new(1.50, 7.50)),
        ("gemini-nano-banana-2.1", ModelPricing::new(1.50, 7.50)),
        ("gemini-3.1-flash-image", ModelPricing::new(0.50, 3.00)),
        // OpenAI standard short-context rates, checked 2026-12-23 against
        // https://developers.openai.com/api/docs/pricing. GPT-5.6 and later also bill
        // cache writes; the 30-minute write rate is used. Models without a cached rate
        // on that page (the `-pro` ids) bill cached input at the full input rate.
        (
            "gpt-6.3-astra",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.40, 10.00),
        ),
        (
            "gpt-6.2-astra",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.40, 10.00),
        ),
        (
            "gpt-6-astra",
            ModelPricing::with_cache_rates(10.00, 50.00, 1.00, 12.50),
        ),
        (
            "gpt-6.2-sol",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "gpt-6.1-sol",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "gpt-6-sol",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.20, 2.50),
        ),
        (
            "gpt-6.1-terra",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.05, 1.25),
        ),
        (
            "gpt-6-luna",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "gpt-5.6-sol",
            ModelPricing::with_cache_rates(5.00, 30.00, 0.50, 6.25),
        ),
        (
            "gpt-5.6-terra",
            ModelPricing::with_cache_rates(2.00, 12.00, 0.20, 2.50),
        ),
        (
            "gpt-5.6-luna",
            ModelPricing::with_cache_rates(0.20, 1.20, 0.02, 0.25),
        ),
        // OpenAI's alias of `gpt-5.6-sol`; see `EXACT_ID_ROWS`.
        (
            "gpt-5.6",
            ModelPricing::with_cache_rates(5.00, 30.00, 0.50, 6.25),
        ),
        ("gpt-5.5-pro", ModelPricing::new(30.00, 180.00)),
        ("gpt-5.5", ModelPricing::with_cached(5.00, 30.00, 0.50)),
        ("gpt-5.4-pro", ModelPricing::new(30.00, 180.00)),
        ("gpt-5.4-mini", ModelPricing::with_cached(0.75, 4.50, 0.075)),
        ("gpt-5.4-nano", ModelPricing::with_cached(0.20, 1.25, 0.02)),
        ("gpt-5.4", ModelPricing::with_cached(2.50, 15.00, 0.25)),
        (
            "gpt-5.3-codex",
            ModelPricing::with_cached(1.75, 14.00, 0.175),
        ),
        ("gpt-5.2-pro", ModelPricing::new(21.00, 168.00)),
        ("gpt-5.2", ModelPricing::with_cached(1.75, 14.00, 0.175)),
        ("gpt-5.1", ModelPricing::with_cached(1.25, 10.00, 0.125)),
        ("gpt-5-pro", ModelPricing::new(15.00, 120.00)),
        ("gpt-5-mini", ModelPricing::with_cached(0.25, 2.00, 0.025)),
        ("gpt-5-nano", ModelPricing::with_cached(0.05, 0.40, 0.005)),
        ("gpt-5", ModelPricing::with_cached(1.25, 10.00, 0.125)),
        ("gpt-4.1-nano", ModelPricing::with_cached(0.10, 0.40, 0.025)),
        ("gpt-4.1-mini", ModelPricing::with_cached(0.40, 1.60, 0.10)),
        ("gpt-4.1", ModelPricing::with_cached(2.00, 8.00, 0.50)),
        ("gpt-4o-mini", ModelPricing::with_cached(0.15, 0.60, 0.075)),
        ("gpt-4o", ModelPricing::with_cached(2.50, 10.00, 1.25)),
        ("o4-mini", ModelPricing::with_cached(1.10, 4.40, 0.275)),
        ("o3-pro", ModelPricing::new(20.00, 80.00)),
        ("o3-mini", ModelPricing::with_cached(1.10, 4.40, 0.55)),
        ("o3", ModelPricing::with_cached(2.00, 8.00, 0.50)),
        ("o1-pro", ModelPricing::new(150.00, 600.00)),
        ("o1-mini", ModelPricing::with_cached(1.10, 4.40, 0.55)),
        ("o1", ModelPricing::with_cached(15.00, 60.00, 7.50)),
        // Anthropic (specific minor versions before family prefixes).
        // December 2026 Claude API ids are dateless; OpenRouter uses dots (`claude-opus-5.5`).
        // Cache-hit rates are the published standard rates; 5-minute ephemeral cache writes
        // are billed at 1.25x base input. Haiku 5.5 uses the <=100k-prompt rate; the
        // rates for longer prompts come from `long_context_multipliers`. Claude 5 rows
        // checked 2026-12-23 against
        // https://platform.claude.com/docs/en/about-claude/pricing.
        (
            "claude-fable-5-2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-fable-5.2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-fable-5-1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-fable-5.1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-fable-5",
            ModelPricing::with_cache_rates(10.00, 50.00, 1.00, 12.50),
        ),
        (
            "claude-fable",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-mythos-5-2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-mythos-5.2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-mythos-5-1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-mythos-5.1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-mythos-5",
            ModelPricing::with_cache_rates(10.00, 50.00, 1.00, 12.50),
        ),
        (
            "claude-opus-5-6",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5.6",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5-5",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5.5",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-sonnet-5-6",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5.6",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5-5",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5.5",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.20, 2.50),
        ),
        (
            "claude-haiku-5-5",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "claude-haiku-5.5",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "claude-haiku-5",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "claude-opus-4-8",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.8",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-7",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.7",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-6",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.6",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-5",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.5",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-1",
            ModelPricing::with_cache_rates(15.00, 75.00, 1.50, 18.75),
        ),
        (
            "claude-opus-4.1",
            ModelPricing::with_cache_rates(15.00, 75.00, 1.50, 18.75),
        ),
        (
            "claude-opus-4",
            ModelPricing::with_cache_rates(15.00, 75.00, 1.50, 18.75),
        ),
        (
            "claude-sonnet-4-6",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4.6",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4-5",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4.5",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-haiku-4-6",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4.6",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4-5",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4.5",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4",
            ModelPricing::with_cache_rates(0.80, 4.00, 0.08, 1.00),
        ),
        (
            "claude-3-7-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3.7-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3-5-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3.5-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3-5-haiku",
            ModelPricing::with_cache_rates(0.80, 4.00, 0.08, 1.00),
        ),
        (
            "claude-3.5-haiku",
            ModelPricing::with_cache_rates(0.80, 4.00, 0.08, 1.00),
        ),
        // Google Gemini (December 2026 paid standard rates, implicit cache).
        // Announced price changes are in `SCHEDULED_PRICE_CHANGES`.
        (
            "gemini-4-carbon",
            ModelPricing::with_cached(2.00, 10.00, 0.10),
        ),
        (
            "gemini-4-argon",
            ModelPricing::with_cached(2.00, 10.00, 0.10),
        ),
        (
            "gemini-4-neon",
            ModelPricing::with_cached(3.00, 15.00, 0.15),
        ),
        (
            "gemini-4-hydrogen",
            ModelPricing::with_cached(1.50, 7.50, 0.075),
        ),
        (
            "gemini-helium",
            ModelPricing::with_cached(1.50, 7.50, 0.075),
        ),
        (
            "gemini-3.8-flash",
            ModelPricing::with_cached(0.75, 3.75, 0.075),
        ),
        (
            "gemini-3.7-flash",
            ModelPricing::with_cached(0.75, 3.75, 0.075),
        ),
        (
            "gemini-3.6-flash",
            ModelPricing::with_cached(0.75, 3.75, 0.075),
        ),
        (
            "gemini-3.5-flash-lite",
            ModelPricing::with_cached(0.30, 2.50, 0.03),
        ),
        (
            "gemini-3.5-flash",
            ModelPricing::with_cached(1.50, 9.00, 0.15),
        ),
        (
            "gemini-3.1-pro",
            ModelPricing::with_cached(2.00, 12.00, 0.20),
        ),
        (
            "gemini-3.1-flash-lite",
            ModelPricing::with_cached(0.25, 1.50, 0.025),
        ),
        ("gemini-3-pro", ModelPricing::with_cached(2.00, 12.00, 0.20)),
        (
            "gemini-3-flash-lite",
            ModelPricing::with_cached(0.25, 1.50, 0.025),
        ),
        (
            "gemini-3-flash",
            ModelPricing::with_cached(0.50, 3.00, 0.05),
        ),
        (
            "gemini-2.5-pro",
            ModelPricing::with_cached(1.25, 10.00, 0.125),
        ),
        (
            "gemini-2.5-flash-lite",
            ModelPricing::with_cached(0.10, 0.40, 0.01),
        ),
        (
            "gemini-2.5-flash",
            ModelPricing::with_cached(0.30, 2.50, 0.03),
        ),
        ("gemini-2.0-flash-lite", ModelPricing::new(0.075, 0.30)),
        (
            "gemini-2.0-flash",
            ModelPricing::with_cached(0.10, 0.40, 0.025),
        ),
        (
            "gemini-1.5-pro",
            ModelPricing::with_cached(1.25, 5.00, 0.3125),
        ),
        (
            "gemini-1.5-flash",
            ModelPricing::with_cached(0.075, 0.30, 0.01875),
        ),
        // xAI Grok 4.x rates for prompts under 200k tokens, checked 2026-12-23 against
        // https://docs.grok.com/docs/models.
        ("grok-4.7", ModelPricing::with_cached(2.00, 6.00, 0.50)),
        ("grok-4.6", ModelPricing::with_cached(2.00, 6.00, 0.50)),
        ("grok-4.5", ModelPricing::with_cached(2.00, 6.00, 0.30)),
        ("grok-4.3", ModelPricing::with_cached(1.25, 2.50, 0.20)),
        ("grok-4.20", ModelPricing::with_cached(1.25, 2.50, 0.20)),
        // DeepSeek, verified 2026-12-23. DeepSeek halves these rates off-peak, but
        // `SCHEDULED_PRICE_CHANGES` only covers one-time changes, not daily peak hours, so
        // these are the peak rates. `DEEPSEEK_OWN_RATE_ROWS` limits where the V4 rows apply.
        // `deepseek-v4-flash` is a legacy alias that DeepSeek bills at the Flash price.
        (
            "deepseek-flash",
            ModelPricing::with_cached(0.30, 1.20, 0.006),
        ),
        (
            "deepseek-v4.1-flash",
            ModelPricing::with_cached(0.30, 1.20, 0.006),
        ),
        (
            "deepseek-v4-flash",
            ModelPricing::with_cached(0.30, 1.20, 0.006),
        ),
        (
            "deepseek-v4-pro",
            ModelPricing::with_cached(1.32, 3.96, 0.044),
        ),
        // Retired on DeepSeek's own API (2026-07-24). Kept for past usage and for
        // third-party hosts that still serve these open weights.
        ("deepseek-r1", ModelPricing::with_cached(0.55, 2.19, 0.14)),
        (
            "deepseek-reasoner",
            ModelPricing::with_cached(0.55, 2.19, 0.14),
        ),
        ("deepseek-v3", ModelPricing::with_cached(0.27, 1.10, 0.07)),
        ("deepseek-chat", ModelPricing::with_cached(0.27, 1.10, 0.07)),
        // Mistral, verified 2026-12-23. The bare and `-latest` ids are Mistral Large 4 and
        // Mistral Small 4. Older snapshots keep their own rates.
        ("mistral-large-2402", ModelPricing::new(2.00, 6.00)),
        ("mistral-large-2407", ModelPricing::new(2.00, 6.00)),
        ("mistral-large-2411", ModelPricing::new(2.00, 6.00)),
        ("mistral-large-2512", ModelPricing::new(0.50, 1.50)),
        ("mistral-large-3", ModelPricing::new(0.50, 1.50)),
        ("mistral-large", ModelPricing::with_cached(0.70, 2.10, 0.07)),
        ("mistral-medium", ModelPricing::new(0.40, 2.00)),
        ("mistral-small-2501", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-2503", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-2506", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-3.1", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-3.2", ModelPricing::new(0.10, 0.30)),
        ("mistral-small", ModelPricing::new(0.15, 0.60)),
        ("codestral", ModelPricing::new(0.30, 0.90)),
        ("ministral-8b", ModelPricing::new(0.10, 0.10)),
        ("ministral-3b", ModelPricing::new(0.04, 0.04)),
    ];

    TABLE
        .iter()
        .find(|(prefix, _)| matches_pricing_row(normalized, prefix))
        .map(|&(_, pricing)| with_long_context_tier(normalized, pricing))
}

/// A published price change that replaces a table row from a given instant on.
struct ScheduledPriceChange {
    model_prefix: &'static str,
    /// Applies to `model_prefix` itself and its `:` tags, but not to longer ids.
    exact_id: bool,
    /// Unix seconds (UTC) from which `pricing` applies.
    effective_from_unix_secs: i64,
    pub(super) pricing: ModelPricing,
}

/// 2026-12-01T00:00:00Z, with the same time zone assumption as below.
const DECEMBER_1_2026_UNIX_SECS: i64 = 1_796_083_200;

/// 2027-01-01T00:00:00Z. Google's page gives a date without a time zone; UTC is assumed.
const JANUARY_1_2027_UNIX_SECS: i64 = 1_798_761_600;

/// Announced price changes, oldest first. The main table holds the rates that apply
/// before the first change, so earlier usage keeps its original cost.
///
/// Gemini 3.6/3.8 Flash promotional rates run "through December 31, 2026" (checked
/// 2026-12-23 against https://aistudio.google.com/docs/pricing).
///
/// Google has served `gemini-2.5-pro` with Gemini 3.8 Flash, at that model's rates, since
/// 2026-12-01 (checked 2026-12-24 against https://aistudio.google.com/docs/deprecations).
/// Ids such as `gemini-2.5-pro-preview-tts` are not routed, so those entries are exact.
///
/// Gemini Carbon and Gemini 4 Argon had introductory rates through 2026-11-30, and
/// Gemini 3.7 Flash has them through 2026-12-31 (checked 2026-12-24 against
/// https://aistudio.google.com/docs/changelog and
/// https://cloud.google.com/vertex-ai/generative-ai/pricing).
const SCHEDULED_PRICE_CHANGES: &[ScheduledPriceChange] = &[
    ScheduledPriceChange {
        model_prefix: "gemini-4-carbon",
        exact_id: false,
        effective_from_unix_secs: DECEMBER_1_2026_UNIX_SECS,
        pricing: ModelPricing::with_cached(4.00, 20.00, 0.20),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-4-argon",
        exact_id: false,
        effective_from_unix_secs: DECEMBER_1_2026_UNIX_SECS,
        pricing: ModelPricing::with_cached(4.00, 20.00, 0.20),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-2.5-pro",
        exact_id: true,
        effective_from_unix_secs: DECEMBER_1_2026_UNIX_SECS,
        pricing: ModelPricing::with_cached(0.75, 3.75, 0.075),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-2.5-pro",
        exact_id: true,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-3.8-flash",
        exact_id: false,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-3.7-flash",
        exact_id: true,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-3.6-flash",
        exact_id: false,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
];

/// Returns the rates from the latest announced price change in effect for `model_id`
/// at `at`, or `None` when no change has taken effect.
///
/// Use this to refresh rates that were looked up earlier, such as a cached model listing.
#[must_use]
pub fn scheduled_model_pricing_at(model_id: &str, at: DateTime<Utc>) -> Option<ModelPricing> {
    let lower = model_id.trim().to_ascii_lowercase();
    if is_zero_cost_id(&lower) {
        return None;
    }
    let normalized = lower.rsplit('/').next().unwrap_or(&lower);
    SCHEDULED_PRICE_CHANGES
        .iter()
        .rev()
        .find(|change| {
            at.timestamp() >= change.effective_from_unix_secs
                && matches_model_prefix(normalized, change.model_prefix)
                && (!change.exact_id || is_exact_id(normalized, change.model_prefix))
        })
        .map(|change| with_long_context_tier(normalized, change.pricing))
}

/// Instants at which any built-in price changes, ascending and without duplicates.
///
/// A looked-up price may be reused only within one of the periods these delimit.
#[must_use]
pub fn pricing_change_instants() -> Vec<DateTime<Utc>> {
    let mut instants: Vec<DateTime<Utc>> = SCHEDULED_PRICE_CHANGES
        .iter()
        .filter_map(|change| DateTime::from_timestamp(change.effective_from_unix_secs, 0))
        .collect();
    instants.sort_unstable();
    instants.dedup();
    instants
}

/// Rows that price one model version only. A later minor version (`gpt-5.7`,
/// `claude-opus-5-7`) must not inherit their rates: siblings are priced differently, and
/// an unpriced request is visible in Usage & Cost while a wrong price is not.
const SINGLE_VERSION_ROWS: &[&str] = &[
    "gpt-5",
    "claude-fable-5",
    "claude-mythos-5",
    "claude-opus-5",
    "claude-sonnet-5",
    "gemini-nano-banana-3",
];

/// Rows whose rates are published for this id only. Longer ids are other models and must
/// stay unpriced instead of inheriting them: `gpt-5.6-cyber` is not the model that the
/// alias `gpt-5.6` names, and Google excludes the Cyber variants of Carbon and Argon from
/// the introductory rates.
const EXACT_ID_ROWS: &[&str] = &[
    "gpt-5.6",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-3.7-flash",
];

/// Returns `true` for `id` itself, with or without a `:` tag such as `:online`.
fn is_exact_id(normalized: &str, id: &str) -> bool {
    normalized.split(':').next() == Some(id)
}

/// DeepSeek V4 rows, which hold the rates of DeepSeek's own API.
const DEEPSEEK_OWN_RATE_ROWS: &[&str] = &[
    "deepseek-flash",
    "deepseek-v4.1-flash",
    "deepseek-v4-flash",
    "deepseek-v4-pro",
];

/// Returns `true` for resold models that a price row would match at the wrong rate. They
/// stay unpriced: that is visible in Usage & Cost, while a wrong price is not.
///
/// - OpenRouter's `deepseek/` and `~deepseek/` ids for DeepSeek V4 cost a fraction of
///   DeepSeek's own rates. DeepSeek's API uses bare ids and Together uses `deepseek-ai/`.
/// - `mistral-small-24b-instruct-2501` is Mistral Small 3 under its open-weight name, not
///   the Mistral Small 4 that the `mistral-small` row prices.
fn is_unpriced_resale_id(lower: &str, normalized: &str) -> bool {
    let vendor = lower.rsplit('/').nth(1).unwrap_or_default();
    let is_resold_deepseek_v4 = vendor.trim_start_matches('~') == "deepseek"
        && DEEPSEEK_OWN_RATE_ROWS
            .iter()
            .any(|row| matches_model_prefix(normalized, row));
    is_resold_deepseek_v4 || matches_model_prefix(normalized, "mistral-small-24b")
}

pub(super) fn matches_pricing_row(normalized: &str, prefix: &str) -> bool {
    matches_model_prefix(normalized, prefix)
        && (!EXACT_ID_ROWS.contains(&prefix) || is_exact_id(normalized, prefix))
        && !(SINGLE_VERSION_ROWS.contains(&prefix)
            && starts_with_minor_version(&normalized[prefix.len()..]))
}

/// Returns `true` for suffixes such as `.7` or `-7-preview`, but not for the base version
/// (`-0`), dated snapshots (`-2025-08-07`, `-20260115`), or named variants (`-codex`).
fn starts_with_minor_version(suffix: &str) -> bool {
    let Some(rest) = suffix.strip_prefix(['.', '-']) else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let ends_cleanly = !rest[digits..].starts_with(|c: char| c.is_ascii_alphanumeric());
    (1..=2).contains(&digits) && ends_cleanly && rest[..digits].bytes().any(|digit| digit != b'0')
}

/// Adds the published long-context tier of a model, if it has one, to its base rates.
///
/// Table rows and scheduled changes both pass through here, so that a price depends on
/// the date and on the prompt length.
fn with_long_context_tier(normalized: &str, pricing: ModelPricing) -> ModelPricing {
    match long_context_multipliers(normalized) {
        Some(tier) => pricing.with_long_context_multipliers(tier),
        None => pricing,
    }
}

/// A long-context tier expressed relative to a model's base rates.
#[derive(Debug, Clone, Copy)]
pub(super) struct LongContextMultipliers {
    pub(super) above_prompt_tokens: u64,
    /// Applies to uncached input, cache reads, and cache writes.
    pub(super) input: f64,
    pub(super) output: f64,
}

/// Returns the long-context tier for a lowercase model id without a vendor prefix.
///
/// Every provider with such a tier publishes rates that are a fixed multiple of its
/// base rates, so the tiers live apart from the price table. Checked 2026-12-23:
/// - <https://developers.openai.com/api/docs/pricing>
/// - <https://platform.claude.com/docs/en/about-claude/pricing#long-context-pricing>
/// - <https://aistudio.google.com/docs/pricing>
/// - <https://docs.grok.com/docs/models>
fn long_context_multipliers(normalized: &str) -> Option<LongContextMultipliers> {
    const OPENAI: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 272_000,
        input: 2.0,
        output: 1.5,
    });
    const HAIKU_5_5: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 100_000,
        input: 5.0,
        output: 5.0,
    });
    const GEMINI_3_1_PRO: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 200_000,
        input: 2.0,
        output: 1.5,
    });
    // xAI's tier starts at 200,000 tokens, where the others start just above theirs.
    const GROK_4: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 199_999,
        input: 2.0,
        output: 2.0,
    });

    // Order more-specific prefixes before general prefixes.
    const TIERS: &[(&str, Option<LongContextMultipliers>)] = &[
        ("gpt-6.3-astra", OPENAI),
        ("gpt-6.2-astra", OPENAI),
        ("gpt-6-astra", OPENAI),
        ("gpt-6.2-sol", OPENAI),
        ("gpt-6.1-sol", OPENAI),
        ("gpt-6-sol", OPENAI),
        ("gpt-6.1-terra", OPENAI),
        ("gpt-6-luna", OPENAI),
        ("gpt-5.6-sol", OPENAI),
        ("gpt-5.6-terra", OPENAI),
        ("gpt-5.6-luna", OPENAI),
        // Alias of `gpt-5.6-sol`.
        ("gpt-5.6", OPENAI),
        ("gpt-5.5", OPENAI),
        // OpenAI lists no long rates for the small GPT-5.4 models.
        ("gpt-5.4-mini", None),
        ("gpt-5.4-nano", None),
        ("gpt-5.4", OPENAI),
        ("claude-haiku-5", HAIKU_5_5),
        ("gemini-3.1-pro", GEMINI_3_1_PRO),
        ("grok-4.7", GROK_4),
        ("grok-4.6", GROK_4),
        ("grok-4.5", GROK_4),
        ("grok-4.3", GROK_4),
        ("grok-4.20", GROK_4),
    ];

    TIERS
        .iter()
        .find(|(prefix, _)| matches_model_prefix(normalized, prefix))
        .and_then(|&(_, tier)| tier)
}

fn matches_model_prefix(normalized: &str, prefix: &str) -> bool {
    let Some(rest) = normalized.strip_prefix(prefix) else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_none_or(|b| matches!(b, b'-' | b'.' | b':' | b'_'))
}
