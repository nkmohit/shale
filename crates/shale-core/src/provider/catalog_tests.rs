use chrono::{DateTime, TimeZone, Utc};

use super::ProviderKind;

use super::catalog::{
    DEFAULT_ANTHROPIC_FAST_MODEL_ID, DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_MODEL_ID,
    DEFAULT_OPENAI_FAST_MODEL_ID, builtin_model_catalog,
};
use super::price_table::{
    default_model_pricing, default_model_pricing_at, pricing_change_instants,
    scheduled_model_pricing_at,
};
use super::pricing::{ModelPricing, estimate_cost_for_model_at};
use super::usage::TokenUsage;

/// Superseded ids that must not come back as a built-in default.
const STALE: &[&str] = &[
    "claude-sonnet-4-20250514",
    "claude-opus-4-20250514",
    "claude-3-5-haiku-20241022",
    "claude-haiku-4-5-20251001",
    "gpt-4.1",
    "gpt-4.1-mini",
    "gpt-4o",
    "o4-mini",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "qwen2.5-coder:14b",
];

#[test]
fn fast_model_defaults_are_priced_and_not_stale() {
    for id in [
        DEFAULT_ANTHROPIC_FAST_MODEL_ID,
        DEFAULT_OPENAI_FAST_MODEL_ID,
        DEFAULT_GOOGLE_FAST_MODEL_ID,
    ] {
        assert!(default_model_pricing(id).is_some(), "{id} has no price");
        assert!(!STALE.contains(&id), "{id} is stale");
    }
}

#[test]
fn deepseek_and_mistral_rows_match_published_prices() {
    // (id, input, output, cached input) in USD per million tokens, 2026-12-23.
    for (id, input, output, cached) in [
        ("deepseek-flash", 0.30, 1.20, Some(0.006)),
        (
            "deepseek-ai/DeepSeek-V4.1-Flash-1017",
            0.30,
            1.20,
            Some(0.006),
        ),
        ("deepseek-v4-flash", 0.30, 1.20, Some(0.006)),
        ("deepseek-v4-pro", 1.32, 3.96, Some(0.044)),
        ("mistral-large-latest", 0.70, 2.10, Some(0.07)),
        ("mistralai/mistral-large-4-0", 0.70, 2.10, Some(0.07)),
        ("mistralai/mistral-large-2512", 0.50, 1.50, None),
        ("mistral-large-2411", 2.00, 6.00, None),
        ("mistral-small-latest", 0.15, 0.60, None),
        ("mistralai/mistral-small-2603", 0.15, 0.60, None),
        ("mistral-small-2506", 0.10, 0.30, None),
        ("mistral-small-2501", 0.10, 0.30, None),
        // Older DeepSeek rows still apply to OpenRouter ids.
        ("deepseek/deepseek-r1", 0.55, 2.19, Some(0.14)),
    ] {
        let pricing =
            default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
        assert_eq!(pricing.input_per_million_usd, input, "{id} input");
        assert_eq!(pricing.output_per_million_usd, output, "{id} output");
        assert_eq!(pricing.cached_input_per_million_usd, cached, "{id} cached");
    }
}

/// OpenRouter ids listed on 2026-12-23 that cost less than the rows they resemble.
#[test]
fn resold_deepseek_v4_and_mistral_small_3_have_no_price() {
    for id in [
        "deepseek/deepseek-v4.1-flash",
        "deepseek/deepseek-v4.1-flash-1017",
        "deepseek/deepseek-v4-flash",
        "deepseek/deepseek-v4-flash:batch",
        "deepseek/deepseek-v4-pro",
        "~deepseek/deepseek-flash-latest",
        "openrouter/deepseek/deepseek-v4-pro",
        "mistralai/mistral-small-24b-instruct-2501",
    ] {
        assert_eq!(default_model_pricing(id), None, "{id}");
    }
    assert_eq!(
        default_model_pricing("deepseek/deepseek-v4-flash:free"),
        Some(ModelPricing::free())
    );
}

#[test]
fn curated_catalog_is_current_and_every_model_is_priced() {
    let catalog = builtin_model_catalog();
    assert!(catalog.iter().any(|model| model.id == DEFAULT_MODEL_ID));

    for model in &catalog {
        assert!(
            model.pricing.is_some(),
            "catalog model {} has no price",
            model.id
        );
        if !model.provider_kind.is_local() {
            assert!(
                default_model_pricing(&model.id).is_some(),
                "price table misses {}",
                model.id
            );
        }
        assert!(
            !STALE.contains(&model.id.as_str()),
            "stale model {} is still curated",
            model.id
        );
    }

    let opus = default_model_pricing("claude-opus-5-5").expect("opus 5.5");
    assert!((opus.input_per_million_usd - 4.0).abs() < 1e-9);
    assert!((opus.output_per_million_usd - 20.0).abs() < 1e-9);
    let or_opus = default_model_pricing("anthropic/claude-opus-5.5").expect("openrouter opus");
    assert_eq!(opus, or_opus);

    let astra = default_model_pricing("openai/gpt-6.3-astra").expect("astra");
    assert!((astra.input_per_million_usd - 8.0).abs() < 1e-9);
    assert!((astra.cached_input_per_million_usd.expect("cache") - 0.40).abs() < 1e-9);

    let hydrogen = default_model_pricing("gemini-4-hydrogen").expect("hydrogen");
    assert!((hydrogen.input_per_million_usd - 1.50).abs() < 1e-9);
    assert!((hydrogen.output_per_million_usd - 7.50).abs() < 1e-9);

    // Older families keep their own rates and are not swallowed by the new prefixes.
    assert!(
        (default_model_pricing("claude-opus-4-20250514")
            .expect("opus 4")
            .input_per_million_usd
            - 15.0)
            .abs()
            < 1e-9
    );
    assert!(
        (default_model_pricing("gpt-5")
            .expect("gpt-5")
            .input_per_million_usd
            - 1.25)
            .abs()
            < 1e-9
    );
    assert!(
        (default_model_pricing("claude-sonnet-4-20250514")
            .expect("sonnet 4")
            .input_per_million_usd
            - 3.0)
            .abs()
            < 1e-9
    );
}

#[test]
fn opus_4_6_to_4_8_claude_5_fable_gemini_3_and_gpt_5_pro_rates() {
    // Opus 4.6, 4.7, 4.8 must resolve to $5/$25 ($0.50 cache-read, $6.25 cache-write),
    // NOT fall through to Opus 4's $15/$75 rate.
    for id in [
        "claude-opus-4-6",
        "claude-opus-4.6",
        "claude-opus-4-7",
        "claude-opus-4.7",
        "claude-opus-4-8",
        "claude-opus-4.8",
        "anthropic/claude-opus-4.8",
        "claude-opus-4-6-20260115",
    ] {
        let p = default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
        assert!(
            (p.input_per_million_usd - 5.0).abs() < 1e-9,
            "{id}: input={}",
            p.input_per_million_usd
        );
        assert!(
            (p.output_per_million_usd - 25.0).abs() < 1e-9,
            "{id}: output={}",
            p.output_per_million_usd
        );
        assert!(
            (p.cached_input_per_million_usd.expect("cached rate") - 0.50).abs() < 1e-9,
            "{id}"
        );
        assert!(
            (p.cache_write_input_per_million_usd
                .expect("cache write rate")
                - 6.25)
                .abs()
                < 1e-9,
            "{id}"
        );
    }

    // Opus 4.0 and 4.1 retain $15/$75 with $1.50 cache-read and $18.75 cache-write.
    for id in [
        "claude-opus-4",
        "claude-opus-4-20250514",
        "claude-opus-4-1",
        "claude-opus-4.1",
    ] {
        let p = default_model_pricing(id).expect("opus 4/4.1");
        assert!((p.input_per_million_usd - 15.0).abs() < 1e-9, "{id}");
        assert!((p.output_per_million_usd - 75.0).abs() < 1e-9, "{id}");
        assert!(
            (p.cache_write_input_per_million_usd.expect("write") - 18.75).abs() < 1e-9,
            "{id}"
        );
    }

    // Claude 5.x & Fable families (both exact and family prefixes) with 1.25x cache write.
    for (id, inp, out, read, write) in [
        ("claude-opus-5-5", 4.00, 20.00, 0.20, 5.00),
        ("claude-opus-5.5", 4.00, 20.00, 0.20, 5.00),
        ("claude-opus-5-0", 5.00, 25.00, 0.50, 6.25),
        ("claude-sonnet-5-5", 2.00, 10.00, 0.10, 2.50),
        ("claude-sonnet-5", 2.00, 10.00, 0.20, 2.50),
        ("claude-haiku-5-5", 0.10, 0.50, 0.01, 0.125),
        ("claude-haiku-5", 0.10, 0.50, 0.01, 0.125),
        ("claude-fable-5-2", 8.00, 40.00, 0.20, 10.00),
        ("claude-fable-5.2", 8.00, 40.00, 0.20, 10.00),
        ("claude-fable-5", 10.00, 50.00, 1.00, 12.50),
    ] {
        let p = default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
        assert!((p.input_per_million_usd - inp).abs() < 1e-9, "{id}");
        assert!((p.output_per_million_usd - out).abs() < 1e-9, "{id}");
        assert!(
            (p.cached_input_per_million_usd.expect("read") - read).abs() < 1e-9,
            "{id}"
        );
        assert!(
            (p.cache_write_input_per_million_usd.expect("write") - write).abs() < 1e-9,
            "{id}"
        );
    }

    // Gemini 3 family models must resolve to accurate rates (not None/$0).
    for (id, inp, out, read) in [
        ("gemini-3-pro", 2.00, 12.00, 0.20),
        ("gemini-3-pro-preview", 2.00, 12.00, 0.20),
        ("gemini-3.1-pro", 2.00, 12.00, 0.20),
        ("gemini-3-flash", 0.50, 3.00, 0.05),
        ("gemini-3-flash-preview", 0.50, 3.00, 0.05),
        ("gemini-3-flash-lite", 0.25, 1.50, 0.025),
        ("gemini-3.1-flash-lite", 0.25, 1.50, 0.025),
        ("gemini-3.5-flash", 1.50, 9.00, 0.15),
        ("gemini-3.5-flash-lite", 0.30, 2.50, 0.03),
        ("google/gemini-3-pro-preview", 2.00, 12.00, 0.20),
    ] {
        let p = default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
        assert!((p.input_per_million_usd - inp).abs() < 1e-9, "{id}");
        assert!((p.output_per_million_usd - out).abs() < 1e-9, "{id}");
        assert!(
            (p.cached_input_per_million_usd.expect("read") - read).abs() < 1e-9,
            "{id}"
        );
    }

    // gpt-5-pro, gpt-5.2-pro, gpt-5.2, and gpt-5.1 must resolve to their own rates
    // and never silently fall through to gpt-5 ($1.25/$10).
    let gpt5_pro = default_model_pricing("gpt-5-pro").expect("gpt-5-pro");
    assert!((gpt5_pro.input_per_million_usd - 15.0).abs() < 1e-9);
    assert!((gpt5_pro.output_per_million_usd - 120.0).abs() < 1e-9);
    assert_eq!(
        default_model_pricing("gpt-5-pro-2025-10-06"),
        Some(gpt5_pro)
    );
    let gpt52_pro = default_model_pricing("gpt-5.2-pro").expect("gpt-5.2-pro");
    assert!((gpt52_pro.input_per_million_usd - 21.0).abs() < 1e-9);
    assert!((gpt52_pro.output_per_million_usd - 168.0).abs() < 1e-9);

    let gpt52 = default_model_pricing("gpt-5.2").expect("gpt-5.2");
    assert!((gpt52.input_per_million_usd - 1.75).abs() < 1e-9);
    assert!((gpt52.output_per_million_usd - 14.0).abs() < 1e-9);
    assert!((gpt52.cached_input_per_million_usd.expect("gpt-5.2 cached") - 0.175).abs() < 1e-9);
    assert_eq!(default_model_pricing("gpt-5.2-2025-12-11"), Some(gpt52));
    assert_eq!(default_model_pricing("openai/gpt-5.2"), Some(gpt52));

    let gpt51 = default_model_pricing("gpt-5.1").expect("gpt-5.1");
    assert!((gpt51.input_per_million_usd - 1.25).abs() < 1e-9);
    assert!((gpt51.output_per_million_usd - 10.0).abs() < 1e-9);
    assert!((gpt51.cached_input_per_million_usd.expect("gpt-5.1 cached") - 0.125).abs() < 1e-9);
    assert_eq!(default_model_pricing("gpt-5.1-2025-11-13"), Some(gpt51));

    // Hosted open-weight models must NOT silently bill $0 on cloud providers;
    // only local providers (Ollama, LmStudio) receive the $0 local fallback.
    let probe_usage = TokenUsage {
        input_tokens: 100_000,
        output_tokens: 20_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    for hosted_id in [
        "llama-3.3-70b-versatile",
        "qwen-qwq-32b",
        "llama-3.3-70b",
        "qwen-3-32b",
        "meta-llama/llama-3.3-70b-instruct",
        "phi-4",
        "gemma-3-27b-it",
    ] {
        assert_eq!(
            default_model_pricing(hosted_id),
            None,
            "cloud open-weight id {hosted_id} must not default to free"
        );
        assert_eq!(
            super::estimate_cost_for_model(
                super::ProviderKind::OpenAiCompatible,
                hosted_id,
                &probe_usage,
            ),
            None,
            "{hosted_id} on OpenAiCompatible must be unpriced"
        );
        assert_eq!(
            super::estimate_cost_for_model(
                super::ProviderKind::OpenRouter,
                hosted_id,
                &probe_usage,
            ),
            None,
            "{hosted_id} on OpenRouter must be unpriced"
        );
        assert_eq!(
            super::estimate_cost_for_model(super::ProviderKind::Ollama, hosted_id, &probe_usage,),
            Some(0.0),
            "{hosted_id} on Ollama must be $0.00"
        );
        assert_eq!(
            super::estimate_cost_for_model(super::ProviderKind::LmStudio, hosted_id, &probe_usage,),
            Some(0.0),
            "{hosted_id} on LmStudio must be $0.00"
        );
    }

    // Cache-write pricing calculation:
    // Opus 4.8: 100k uncached ($5/M = $0.50) + 200k cache-read ($0.50/M = $0.10)
    //         + 400k cache-write ($6.25/M = $2.50) + 50k output ($25/M = $1.25) = $4.35.
    let opus48 = default_model_pricing("claude-opus-4-8").expect("opus 4.8");
    let usage = TokenUsage {
        input_tokens: 700_000,
        output_tokens: 50_000,
        reasoning_tokens: 0,
        cached_tokens: 200_000,
        cache_creation_tokens: 400_000,
        provider_cost_usd: None,
    };
    let cost = opus48.estimate_cost_usd(&usage);
    assert!((cost - 4.35).abs() < 1e-9, "got {cost}");

    // Over-large cached + cache_creation clamps cleanly without underflow.
    let clamped = opus48.estimate_cost_usd(&TokenUsage {
        input_tokens: 100_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 80_000,
        cache_creation_tokens: 50_000,
        provider_cost_usd: None,
    });
    // 80k cached @ $0.50/M ($0.04) + 20k cache-write @ $6.25/M ($0.125) = $0.165.
    assert!((clamped - 0.165).abs() < 1e-9, "got {clamped}");

    // Models without a distinct cache-write rate bill cache_creation_tokens at base input.
    let no_write_rate = ModelPricing::with_cached(2.0, 10.0, 0.20);
    let fallback_cost = no_write_rate.estimate_cost_usd(&TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 500_000,
        provider_cost_usd: None,
    });
    assert!((fallback_cost - 2.0).abs() < 1e-9, "got {fallback_cost}");

    // TokenUsage SQLite backward compatibility: JSON without cache_creation_tokens defaults to 0.
    let legacy: TokenUsage = serde_json::from_str(
        r#"{"input_tokens":100,"output_tokens":50,"reasoning_tokens":10,"cached_tokens":20}"#,
    )
    .expect("legacy TokenUsage JSON");
    assert_eq!(legacy.cache_creation_tokens, 0);
    let combined = legacy + usage;
    assert_eq!(combined.cache_creation_tokens, 400_000);
}
#[test]
fn model_params_saved_before_the_tools_toggle_still_send_tools() {
    let legacy = r#"{"temperature":0.7,"top_p":null,"max_tokens":null,"reasoning_effort":null,"system_prompt":null}"#;
    let mut params: super::ModelParams = serde_json::from_str(legacy).expect("legacy ModelParams");
    assert_eq!(params, super::ModelParams::default());
    assert!(params.tools_enabled);

    params.tools_enabled = false;
    let json = serde_json::to_string(&params).expect("serialize");
    assert_eq!(
        serde_json::from_str::<super::ModelParams>(&json).expect("round trip"),
        params
    );
}

fn utc(year: i32, month: u32, day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, 0, 0, 0)
        .single()
        .expect("valid UTC date")
}

/// Prices checked 2026-12-23 on the providers' official pages:
/// https://developers.openai.com/api/docs/pricing (Standard, short context),
/// https://platform.claude.com/docs/en/about-claude/pricing and
/// https://aistudio.google.com/docs/pricing (paid tier, Standard).
#[test]
fn current_model_ids_use_their_published_rates() {
    let write = ModelPricing::with_cache_rates;
    let cached = ModelPricing::with_cached;
    let uncached = ModelPricing::new;
    let checked_on = utc(2026, 12, 23);
    for (id, expected) in [
        ("gpt-6.3-astra", write(8.00, 40.00, 0.40, 10.00)),
        ("gpt-6.2-astra", write(8.00, 40.00, 0.40, 10.00)),
        ("gpt-6-astra", write(10.00, 50.00, 1.00, 12.50)),
        ("gpt-6.2-sol", write(2.00, 10.00, 0.10, 2.50)),
        ("gpt-6.1-sol", write(2.00, 10.00, 0.10, 2.50)),
        ("gpt-6-sol", write(2.00, 10.00, 0.20, 2.50)),
        ("gpt-6.1-terra", write(1.00, 5.00, 0.05, 1.25)),
        ("gpt-6-luna", write(0.10, 0.50, 0.01, 0.125)),
        ("gpt-5.6-sol", write(5.00, 30.00, 0.50, 6.25)),
        ("gpt-5.6", write(5.00, 30.00, 0.50, 6.25)),
        ("openai/gpt-5.6", write(5.00, 30.00, 0.50, 6.25)),
        ("gpt-5.6-terra", write(2.00, 12.00, 0.20, 2.50)),
        ("gpt-5.6-luna", write(0.20, 1.20, 0.02, 0.25)),
        ("gpt-5.5", cached(5.00, 30.00, 0.50)),
        ("openai/gpt-5.5", cached(5.00, 30.00, 0.50)),
        ("gpt-5.5-2026-04-23", cached(5.00, 30.00, 0.50)),
        ("gpt-5.5-pro", uncached(30.00, 180.00)),
        ("gpt-5.5-pro-2026-04-23", uncached(30.00, 180.00)),
        ("gpt-5.4", cached(2.50, 15.00, 0.25)),
        ("gpt-5.4-pro", uncached(30.00, 180.00)),
        ("gpt-5.4-mini", cached(0.75, 4.50, 0.075)),
        ("gpt-5.4-nano", cached(0.20, 1.25, 0.02)),
        ("gpt-5.3-codex", cached(1.75, 14.00, 0.175)),
        ("openai/gpt-5.3-codex", cached(1.75, 14.00, 0.175)),
        ("claude-opus-5-6", write(4.00, 20.00, 0.20, 5.00)),
        ("claude-opus-5.6", write(4.00, 20.00, 0.20, 5.00)),
        ("claude-opus-5-5", write(4.00, 20.00, 0.20, 5.00)),
        ("claude-opus-5", write(5.00, 25.00, 0.50, 6.25)),
        ("anthropic/claude-opus-5", write(5.00, 25.00, 0.50, 6.25)),
        ("claude-sonnet-5-6", write(2.00, 10.00, 0.10, 2.50)),
        ("claude-sonnet-5.6", write(2.00, 10.00, 0.10, 2.50)),
        ("claude-sonnet-5", write(2.00, 10.00, 0.20, 2.50)),
        ("claude-fable-5-2", write(8.00, 40.00, 0.20, 10.00)),
        ("claude-fable-5-1", write(10.00, 50.00, 0.25, 12.50)),
        ("claude-fable-5.1", write(10.00, 50.00, 0.25, 12.50)),
        ("claude-fable-5", write(10.00, 50.00, 1.00, 12.50)),
        ("claude-mythos-5-2", write(8.00, 40.00, 0.20, 10.00)),
        ("claude-mythos-5.2", write(8.00, 40.00, 0.20, 10.00)),
        ("claude-mythos-5-1", write(10.00, 50.00, 0.25, 12.50)),
        ("claude-mythos-5.1", write(10.00, 50.00, 0.25, 12.50)),
        ("claude-mythos-5", write(10.00, 50.00, 1.00, 12.50)),
        ("gemini-helium", cached(1.50, 7.50, 0.075)),
        ("google/gemini-helium", cached(1.50, 7.50, 0.075)),
        ("gemini-2.5-flash", cached(0.30, 2.50, 0.03)),
        ("gemini-2.5-flash-lite", cached(0.10, 0.40, 0.01)),
    ] {
        // Long-context tiers are covered by `tests/long_context_pricing_516.rs`.
        let base_rates = default_model_pricing_at(id, checked_on).map(|pricing| ModelPricing {
            long_context: None,
            ..pricing
        });
        assert_eq!(base_rates, Some(expected), "{id}");
    }
}

#[test]
fn base_version_rows_do_not_price_later_minor_versions() {
    for later in [
        "gpt-5.3",
        "gpt-5.6-cyber",
        "gpt-5.7",
        "gpt-5.7-pro",
        "gpt-5.10",
        "claude-opus-5-7",
        "claude-opus-5.7",
        "claude-sonnet-5-7-20270115",
        "claude-mythos-5-3",
    ] {
        assert_eq!(default_model_pricing(later), None, "{later}");
    }
    for (same_version, base) in [
        ("gpt-5-2025-08-07", "gpt-5"),
        ("gpt-5-chat-latest", "gpt-5"),
        ("gpt-5-codex", "gpt-5"),
        ("claude-opus-5-20260724", "claude-opus-5"),
        ("claude-opus-5:thinking", "claude-opus-5"),
    ] {
        let pricing = default_model_pricing(same_version);
        assert!(pricing.is_some(), "{same_version}");
        assert_eq!(pricing, default_model_pricing(base), "{same_version}");
    }
}

#[test]
fn gemini_2_5_pro_follows_the_gemini_3_8_flash_rates_it_is_routed_to() {
    let own = ModelPricing::with_cached(1.25, 10.00, 0.125);
    let promotion = ModelPricing::with_cached(0.75, 3.75, 0.075);
    let regular = ModelPricing::with_cached(1.50, 7.50, 0.15);
    let one_second = chrono::Duration::seconds(1);
    let routed = utc(2026, 12, 1);
    let promotion_end = utc(2027, 1, 1);

    for id in ["gemini-2.5-pro", "google/gemini-2.5-pro"] {
        for (at, expected) in [
            (routed - one_second, own),
            (routed, promotion),
            (promotion_end - one_second, promotion),
            (promotion_end, regular),
        ] {
            assert_eq!(
                default_model_pricing_at(id, at),
                Some(expected),
                "{id} at {at}"
            );
        }
    }

    // The speech model is not routed, so neither change may reach it.
    for at in [routed, promotion_end] {
        assert_eq!(
            scheduled_model_pricing_at("gemini-2.5-pro-preview-tts", at),
            None
        );
    }
    assert_eq!(
        default_model_pricing_at("google/gemini-2.5-pro:free", promotion_end),
        Some(ModelPricing::free())
    );
}

#[test]
fn gemini_flash_promotion_ends_with_the_message_date() {
    let promotion = ModelPricing::with_cached(0.75, 3.75, 0.075);
    let regular = ModelPricing::with_cached(1.50, 7.50, 0.15);
    let change = utc(2027, 1, 1);
    let last_promotional_second = change - chrono::Duration::seconds(1);
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..TokenUsage::default()
    };
    assert_eq!(pricing_change_instants(), vec![utc(2026, 12, 1), change]);

    for id in [
        "gemini-3.6-flash",
        "gemini-3.7-flash",
        "google/gemini-3.7-flash",
        "gemini-3.8-flash",
        "google/gemini-3.8-flash",
    ] {
        assert_eq!(
            default_model_pricing_at(id, last_promotional_second),
            Some(promotion),
            "{id}"
        );
        assert_eq!(default_model_pricing_at(id, change), Some(regular), "{id}");
        assert_eq!(
            scheduled_model_pricing_at(id, last_promotional_second),
            None
        );
        assert_eq!(scheduled_model_pricing_at(id, change), Some(regular));

        for (at, expected) in [(last_promotional_second, 4.50), (change, 9.00)] {
            let cost =
                estimate_cost_for_model_at(ProviderKind::Google, id, &usage, at).expect("priced");
            assert!((cost - expected).abs() < 1e-9, "{id} at {at}: {cost}");
        }
    }

    // OpenRouter `:free` variants must not pick up the scheduled paid rates.
    for id in [
        "google/gemini-3.6-flash:free",
        "google/gemini-3.7-flash:free",
        "google/gemini-3.8-flash:free",
    ] {
        for at in [last_promotional_second, change] {
            assert_eq!(
                default_model_pricing_at(id, at),
                Some(ModelPricing::free()),
                "{id} at {at}"
            );
            assert_eq!(scheduled_model_pricing_at(id, at), None, "{id} at {at}");
            assert_eq!(
                estimate_cost_for_model_at(ProviderKind::OpenRouter, id, &usage, at),
                Some(0.0),
                "{id} at {at}"
            );
        }
    }

    // Local runtimes stay free, and models without an announced change are unaffected.
    assert_eq!(
        default_model_pricing_at("ollama/gemini-3.8-flash", change),
        Some(ModelPricing::free())
    );
    assert_eq!(scheduled_model_pricing_at("gemini-3.5-flash", change), None);
    // No page lists a price for variants of 3.7 Flash.
    for at in [last_promotional_second, change] {
        assert_eq!(default_model_pricing_at("gemini-3.7-flash-tts", at), None);
    }
}

#[test]
fn gemini_carbon_and_argon_introductory_rates_end_on_december_1() {
    let introductory = ModelPricing::with_cached(2.00, 10.00, 0.10);
    let regular = ModelPricing::with_cached(4.00, 20.00, 0.20);
    let change = utc(2026, 12, 1);
    let last_introductory_second = change - chrono::Duration::seconds(1);

    for id in [
        "gemini-4-carbon",
        "google/gemini-4-carbon",
        "gemini-4-argon",
        "google/gemini-4-argon",
    ] {
        for (at, expected) in [
            (last_introductory_second, introductory),
            (change, regular),
            (utc(2027, 1, 1), regular),
        ] {
            assert_eq!(
                default_model_pricing_at(id, at),
                Some(expected),
                "{id} at {at}"
            );
        }
    }

    // The Cyber variants never had the introductory rates.
    let cyber = "gemini-4-carbon-cyber-permissive";
    assert_eq!(
        default_model_pricing_at(cyber, last_introductory_second),
        None
    );
    assert_eq!(default_model_pricing_at(cyber, change), Some(regular));
}

#[test]
fn provider_billed_cost_takes_precedence_and_validates() {
    use crate::reply_pricing::{ReplyPricing, reply_cost_usd};
    use crate::tree::{Message, MessageStatus};
    use crate::{ConversationId, ProviderKind};

    let base = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..TokenUsage::default()
    };
    let legacy_json = serde_json::to_string(&base).unwrap();
    assert!(!legacy_json.contains("provider_cost_usd"));

    let billed = TokenUsage {
        provider_cost_usd: Some(0.00042),
        ..base
    };
    let round_trip: TokenUsage =
        serde_json::from_str(&serde_json::to_string(&billed).unwrap()).unwrap();
    assert_eq!(round_trip.provider_cost_usd, Some(0.00042));

    let summed = billed
        + TokenUsage {
            provider_cost_usd: Some(0.00058),
            ..base
        };
    assert!((summed.billed_cost_usd().unwrap() - 0.001).abs() < 1e-12);
    assert_eq!((billed + base).billed_cost_usd(), None);

    let rates = ReplyPricing::Rates(ModelPricing::new(10.0, 20.0));
    let mut msg = Message::assistant(
        ConversationId::new(),
        None,
        ProviderKind::OpenRouter,
        "anthropic/claude-sonnet-4.5",
        "hi",
        MessageStatus::Complete,
    );
    msg.pricing = Some(rates);
    msg.usage = Some(billed);
    assert_eq!(msg.estimated_cost_usd(), Some(0.00042));
    assert_eq!(rates.cost_usd(&billed, 1), Some(0.00042));
    assert_eq!(ReplyPricing::Unknown.cost_usd(&billed, 1), Some(0.00042));
    assert_eq!(
        reply_cost_usd(
            Some(ReplyPricing::Unknown),
            ProviderKind::OpenRouter,
            "unknown/model",
            &billed,
            1,
            Utc::now(),
        ),
        Some(0.00042)
    );

    // Zero cost is authoritative.
    let free = TokenUsage {
        provider_cost_usd: Some(0.0),
        ..base
    };
    msg.usage = Some(free);
    assert_eq!(msg.estimated_cost_usd(), Some(0.0));

    // Absent, NaN, negative, and infinite costs fall back to local pricing estimates ($30.00).
    for invalid in [None, Some(f64::NAN), Some(-0.5), Some(f64::INFINITY)] {
        let usage = TokenUsage {
            provider_cost_usd: invalid,
            ..base
        };
        msg.usage = Some(usage);
        let cost = msg.estimated_cost_usd().unwrap();
        assert!((cost - 30.0).abs() < 1e-9, "{invalid:?}: {cost}");
        assert!((rates.cost_usd(&usage, 1).unwrap() - 30.0).abs() < 1e-9);
    }
}
