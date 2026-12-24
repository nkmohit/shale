//! Prompt-length pricing tiers (#516): long prompts bill the whole request at higher rates.
//!
//! Expected amounts use the providers' published standard rates, checked 2026-12-23.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::json;
use shale_core::{
    ConversationId, Message, MessageStatus, ModelPricing, ProviderKind, TokenUsage, ToolCallRecord,
    default_model_pricing, estimate_cost_for_model, estimate_turn_cost_usd, turn_request_count,
};

const MILLION: f64 = 1_000_000.0;

fn usage(input_tokens: u64, output_tokens: u64) -> TokenUsage {
    TokenUsage {
        input_tokens,
        output_tokens,
        ..TokenUsage::default()
    }
}

#[track_caller]
fn assert_usd(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "{what}: got ${actual}, expected ${expected}"
    );
}

#[test]
fn rates_switch_for_the_whole_request_at_each_published_threshold() {
    use ProviderKind::{Anthropic, Google, OpenAi, OpenAiCompatible, OpenRouter};
    // (input, cached input, output) per million tokens, below and above the threshold.
    type Rates = (f64, f64, f64);
    #[rustfmt::skip]
    let cases: &[(ProviderKind, &str, u64, Rates, Rates)] = &[
        // Provider, model, largest prompt billed at the base rates, base, long.
        (OpenAi, "gpt-6.3-astra", 272_000, (8.00, 0.40, 40.00), (16.00, 0.80, 60.00)),
        (OpenAi, "gpt-6.2-astra", 272_000, (8.00, 0.40, 40.00), (16.00, 0.80, 60.00)),
        (OpenAi, "gpt-6-astra", 272_000, (10.00, 1.00, 50.00), (20.00, 2.00, 75.00)),
        (OpenAi, "gpt-6.2-sol", 272_000, (2.00, 0.10, 10.00), (4.00, 0.20, 15.00)),
        (OpenRouter, "openai/gpt-6.2-sol", 272_000, (2.00, 0.10, 10.00), (4.00, 0.20, 15.00)),
        (OpenAi, "gpt-6.1-sol", 272_000, (2.00, 0.10, 10.00), (4.00, 0.20, 15.00)),
        (OpenAi, "gpt-6-sol", 272_000, (2.00, 0.20, 10.00), (4.00, 0.40, 15.00)),
        (OpenAi, "gpt-6.1-terra", 272_000, (1.00, 0.05, 5.00), (2.00, 0.10, 7.50)),
        (OpenAi, "gpt-6-luna", 272_000, (0.10, 0.01, 0.50), (0.20, 0.02, 0.75)),
        (OpenAi, "gpt-5.6-sol", 272_000, (5.00, 0.50, 30.00), (10.00, 1.00, 45.00)),
        // OpenAI's alias of GPT-5.6 Sol.
        (OpenAi, "gpt-5.6", 272_000, (5.00, 0.50, 30.00), (10.00, 1.00, 45.00)),
        (OpenAi, "gpt-5.6-terra", 272_000, (2.00, 0.20, 12.00), (4.00, 0.40, 18.00)),
        (OpenAi, "gpt-5.6-luna", 272_000, (0.20, 0.02, 1.20), (0.40, 0.04, 1.80)),
        (OpenAi, "gpt-5.5", 272_000, (5.00, 0.50, 30.00), (10.00, 1.00, 45.00)),
        // The `-pro` ids have no cached rate, so cached input costs the full input rate.
        (OpenAi, "gpt-5.5-pro", 272_000, (30.00, 30.00, 180.00), (60.00, 60.00, 270.00)),
        (OpenAi, "gpt-5.4", 272_000, (2.50, 0.25, 15.00), (5.00, 0.50, 22.50)),
        (OpenAi, "gpt-5.4-pro", 272_000, (30.00, 30.00, 180.00), (60.00, 60.00, 270.00)),
        (Anthropic, "claude-haiku-5-5", 100_000, (0.10, 0.01, 0.50), (0.50, 0.05, 2.50)),
        (OpenRouter, "anthropic/claude-haiku-5.5", 100_000, (0.10, 0.01, 0.50), (0.50, 0.05, 2.50)),
        (Google, "gemini-3.1-pro-preview", 200_000, (2.00, 0.20, 12.00), (4.00, 0.40, 18.00)),
        // xAI's long rates already apply at exactly 200,000 tokens.
        (OpenAiCompatible, "grok-4.7", 199_999, (2.00, 0.50, 6.00), (4.00, 1.00, 12.00)),
        (OpenAiCompatible, "grok-4.6", 199_999, (2.00, 0.50, 6.00), (4.00, 1.00, 12.00)),
        (OpenAiCompatible, "grok-4.5", 199_999, (2.00, 0.30, 6.00), (4.00, 0.60, 12.00)),
        (OpenAiCompatible, "grok-4.3", 199_999, (1.25, 0.20, 2.50), (2.50, 0.40, 5.00)),
        (OpenAiCompatible, "grok-4.20-0309-reasoning", 199_999, (1.25, 0.20, 2.50), (2.50, 0.40, 5.00)),
        (OpenRouter, "x-ai/grok-4.7", 199_999, (2.00, 0.50, 6.00), (4.00, 1.00, 12.00)),
    ];

    for &(provider, model, last_base_prompt, base, long) in cases {
        // Covers one token below, exactly at, and one above every published threshold. xAI's
        // 200,000 is the first long prompt; the others are the last base prompt.
        for (input_tokens, (input, cached, output)) in [
            (last_base_prompt - 1, base),
            (last_base_prompt, base),
            (last_base_prompt + 1, long),
            (last_base_prompt + 2, long),
        ] {
            // Cache reads count toward the threshold and are billed at the tier's rate.
            let request = TokenUsage {
                cached_tokens: 50_000,
                ..usage(input_tokens, 4_000)
            };
            let expected =
                ((input_tokens - 50_000) as f64 * input + 50_000.0 * cached + 4_000.0 * output)
                    / MILLION;
            assert_usd(
                estimate_cost_for_model(provider, model, &request).expect("priced"),
                expected,
                &format!("{model} at {input_tokens} prompt tokens"),
            );
        }
    }
}

#[test]
fn issue_examples_and_next_turn_estimate_use_long_rates() {
    let sol = estimate_cost_for_model(ProviderKind::OpenAi, "gpt-6.2-sol", &usage(500_000, 4_000));
    assert_usd(sol.unwrap(), 2.06, "gpt-6.2-sol");
    let next_turn = estimate_turn_cost_usd(ProviderKind::OpenAi, "gpt-6.2-sol", 500_000, 4_000);
    assert_usd(next_turn.unwrap(), 2.06, "next-turn estimate");
    let haiku = estimate_cost_for_model(
        ProviderKind::Anthropic,
        "claude-haiku-5-5",
        &usage(500_000, 2_000),
    );
    assert_usd(haiku.unwrap(), 0.255, "claude-haiku-5-5");
}

#[test]
fn haiku_cache_writes_count_toward_the_threshold_and_use_the_long_rate() {
    let mostly_cached = TokenUsage {
        cached_tokens: 60_000,
        cache_creation_tokens: 40_000,
        ..usage(100_001, 1_000)
    };
    let cost = estimate_cost_for_model(ProviderKind::Anthropic, "claude-haiku-5-5", &mostly_cached);
    let expected = (1.0 * 0.50 + 60_000.0 * 0.05 + 40_000.0 * 0.625 + 1_000.0 * 2.50) / MILLION;
    assert_usd(cost.unwrap(), expected, "claude-haiku-5-5");
}

#[test]
fn models_without_published_long_rates_have_no_tier() {
    for model in [
        "gpt-5.4-mini",
        "gpt-5.4-nano",
        "gpt-5.2",
        "gpt-4.1",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-4-5",
        "gemini-3.1-flash-lite",
        "gemini-4-hydrogen",
    ] {
        let pricing = default_model_pricing(model).expect(model);
        assert_eq!(pricing.long_context, None, "{model}");
    }
}

#[test]
fn local_models_stay_free_at_any_prompt_length() {
    let cost = estimate_cost_for_model(ProviderKind::Ollama, "gpt-5.5", &usage(900_000, 9_000));
    assert_eq!(cost, Some(0.0));
}

#[test]
fn tool_loop_usage_is_not_mistaken_for_one_long_prompt() {
    let mut turn = Message::assistant(
        ConversationId::new(),
        None,
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        "done",
        MessageStatus::Complete,
    );
    for round in 0..2 {
        // Two calls per round: requests are counted by round, not by call.
        for _ in 0..2 {
            let mut call = ToolCallRecord::pending("fs", "read", json!({}));
            call.round_index = Some(round);
            turn.tool_calls.push(call);
        }
    }

    // Three requests of 150k tokens each stay at the base rates.
    turn.usage = Some(usage(450_000, 3_000));
    assert_usd(turn.estimated_cost_usd().unwrap(), 0.93, "short prompts");
    // Three requests of 300k tokens each are all above the threshold.
    turn.usage = Some(usage(900_000, 3_000));
    assert_usd(turn.estimated_cost_usd().unwrap(), 3.645, "long prompts");
    // The same total without tool calls was a single request.
    turn.tool_calls.clear();
    turn.usage = Some(usage(450_000, 3_000));
    assert_usd(turn.estimated_cost_usd().unwrap(), 1.845, "single request");
}

#[test]
fn turn_request_count_adds_the_final_answer_only_to_completed_turns() {
    assert_eq!(turn_request_count(None, true), 1);
    assert_eq!(turn_request_count(None, false), 1);
    assert_eq!(turn_request_count(Some(0), true), 2);
    assert_eq!(turn_request_count(Some(0), false), 1);
    assert_eq!(turn_request_count(Some(2), true), 4);
}

#[test]
fn pricing_saved_before_tiers_existed_still_loads() {
    let legacy: ModelPricing =
        serde_json::from_str(r#"{"input_per_million_usd":2.0,"output_per_million_usd":10.0}"#)
            .unwrap();
    assert_eq!(legacy, ModelPricing::new(2.0, 10.0));
    let tiered = default_model_pricing("gpt-6.2-sol").unwrap();
    let round_trip: ModelPricing =
        serde_json::from_str(&serde_json::to_string(&tiered).unwrap()).unwrap();
    assert_eq!(round_trip, tiered);
}
