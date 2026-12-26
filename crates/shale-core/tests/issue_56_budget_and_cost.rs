//! Acceptance tests for live next-turn context budget estimation, turn cost
//! estimation, and spend/auto-title preference sanitization (#56).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_core::{
    AppPreferences, Attachment, AttachmentKind, AutoTitleMode, ConversationId, Message,
    MessageStatus, ProviderKind, TokenUsage, estimate_next_turn_budget, estimate_turn_cost_usd,
};

#[test]
fn estimate_next_turn_budget_does_not_double_count_history_and_flags_small_window() {
    let conv_id = ConversationId::new();
    let long_body = "architecture planning token budget verification ".repeat(220);

    let mut u1 = Message::user(conv_id, None, long_body.clone());
    u1.usage = Some(TokenUsage {
        input_tokens: 120_000,
        output_tokens: 0,
        ..TokenUsage::default()
    });

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        long_body.clone(),
        MessageStatus::Complete,
    );
    // Deliberately inflate historical cumulative usage to prove estimate_next_turn_budget
    // evaluates actual active-path tokens rather than summing historical usage.input_tokens.
    a1.usage = Some(TokenUsage {
        input_tokens: 180_000,
        output_tokens: 25_000,
        ..TokenUsage::default()
    });

    let mut u2 = Message::user(conv_id, Some(a1.id), long_body.clone());
    let mut a2 = Message::assistant(
        conv_id,
        Some(u2.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        long_body,
        MessageStatus::Complete,
    );
    a2.usage = Some(TokenUsage {
        input_tokens: 195_000,
        output_tokens: 30_000,
        ..TokenUsage::default()
    });
    u2.usage = None;

    let path = [&u1, &a1, &u2, &a2];
    let attachment = Attachment {
        id: shale_core::AttachmentId::new(),
        name: "design.md".into(),
        mime_type: "text/markdown".into(),
        kind: AttachmentKind::File,
        size_bytes: 16_000,
        path: Some("design.md".into()),
        data_base64: None,
        blob_sha256: None,
    };
    let draft = "Summarize our remaining milestones for this release.";

    let large = estimate_next_turn_budget(
        Some("You are a concise Rust systems architect."),
        &path,
        draft,
        std::slice::from_ref(&attachment),
        200_000,
    );
    assert!(
        large.used_tokens > 4_000 && large.used_tokens < 25_000,
        "expected realistic active-path + attachment token count without historical double-counting, got {}",
        large.used_tokens
    );
    assert!(!large.is_over_budget());
    assert!(!large.is_near_limit(0.85));

    // Switching to an 8k model immediately flags near-limit and over-budget.
    let small = estimate_next_turn_budget(
        Some("You are a concise Rust systems architect."),
        &path,
        draft,
        &[attachment],
        8_000,
    );
    assert_eq!(small.used_tokens, large.used_tokens);
    assert!(small.is_near_limit(0.85));
    assert!(small.is_over_budget());
    assert_eq!(small.remaining_tokens, 0);
}

#[test]
fn estimate_turn_cost_usd_prices_remote_models_and_zeros_local_models() {
    let remote = estimate_turn_cost_usd(
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        10_000,
        1_024,
    )
    .expect("built-in Anthropic model should have pricing");
    assert!(remote > 0.0);

    let local = estimate_turn_cost_usd(ProviderKind::Ollama, "llama3.3:70b", 10_000, 1_024)
        .expect("local model should price at $0.00");
    assert!((local - 0.0).abs() < 1e-12);
}

#[test]
fn preferences_sanitize_and_roundtrip_budget_and_autotitle_fields() {
    let mut prefs = AppPreferences {
        monthly_budget_usd: 40.0,
        budget_warning_pct: 150.0,
        confirm_over_budget_send: true,
        auto_title_mode: AutoTitleMode::FastModel,
        ..AppPreferences::default()
    };
    prefs.sanitize();
    assert!((prefs.budget_warning_pct - 100.0).abs() < 1e-6);

    let json = serde_json::to_string(&prefs).expect("serialize prefs");
    let decoded: AppPreferences = serde_json::from_str(&json).expect("deserialize prefs");
    assert_eq!(decoded.auto_title_mode, AutoTitleMode::FastModel);
    assert!(decoded.confirm_over_budget_send);
    assert!((decoded.monthly_budget_usd - 40.0).abs() < 1e-6);
}
