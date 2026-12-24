use super::*;

// ============================================================================
// 3. Context-Window Budget, Branch Compaction, Auto-Title & Spend Guardrails
// ============================================================================

fn sample_attachment(kind: AttachmentKind, name: &str, size_bytes: u64) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: match kind {
            AttachmentKind::Image => "image/png".into(),
            AttachmentKind::File | AttachmentKind::TextSnippet => "text/plain".into(),
        },
        kind,
        size_bytes,
        path: Some(name.into()),
        data_base64: None,
    }
}

fn make_turn(conv: ConversationId, role: Role, content: &str) -> Message {
    match role {
        Role::System => Message::system(conv, None, content),
        Role::User => Message::user(conv, None, content),
        Role::Assistant => Message::assistant(
            conv,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            content,
            MessageStatus::Complete,
        ),
        Role::Tool => {
            let mut m = Message::user(conv, None, content);
            m.role = Role::Tool;
            m
        }
    }
}

#[test]
fn context_budget_status_transitions_healthy_warning_critical() {
    let healthy = ContextWindowBudget::from_counts(500, 1_000);
    assert_eq!(healthy.status, BudgetStatus::Healthy);
    assert!((healthy.utilization_pct - 50.0).abs() < 1e-6);
    assert_eq!(healthy.remaining_tokens, 500);
    assert!(!healthy.is_over_budget());
    assert!(!healthy.should_suggest_compaction());

    let warning = ContextWindowBudget::from_counts(750, 1_000);
    assert_eq!(warning.status, BudgetStatus::Warning);
    assert!(!warning.should_suggest_compaction());

    let suggest_compact = ContextWindowBudget::from_counts(850, 1_000);
    assert_eq!(suggest_compact.status, BudgetStatus::Warning);
    assert!(suggest_compact.should_suggest_compaction());

    let critical = ContextWindowBudget::from_counts(900, 1_000);
    assert_eq!(critical.status, BudgetStatus::Critical);
    assert!(critical.should_suggest_compaction());

    let over = ContextWindowBudget::from_counts(1_250, 1_000);
    assert_eq!(over.status, BudgetStatus::Critical);
    assert_eq!(over.remaining_tokens, 0);
    assert!(over.is_over_budget());
    assert!(over.utilization_pct > 120.0);
}

#[test]
fn context_budget_zero_limit_and_custom_thresholds_edge_cases() {
    let empty_zero = ContextWindowBudget::from_counts(0, 0);
    assert_eq!(empty_zero.status, BudgetStatus::Healthy);
    assert_eq!(empty_zero.utilization_pct, 0.0);

    let used_zero = ContextWindowBudget::from_counts(10, 0);
    assert_eq!(used_zero.status, BudgetStatus::Critical);
    assert!(used_zero.is_over_budget());

    let custom = ContextWindowBudget::from_counts_with_thresholds(
        600,
        1_000,
        BudgetThresholds {
            warning_pct: 50.0,
            critical_pct: 80.0,
        },
    );
    assert_eq!(custom.status, BudgetStatus::Warning);
}

#[test]
fn context_budget_breakdown_counts_system_history_attachments_draft_without_double_count() {
    let conv = ConversationId::new();
    let u1 = make_turn(
        conv,
        Role::User,
        "Explain how Myers diff finds the middle snake.",
    );
    let a1 = make_turn(
        conv,
        Role::Assistant,
        "Myers searches forward and backward diagonals until paths overlap in linear space.",
    );
    let path = vec![&u1, &a1];
    let attachments = vec![
        sample_attachment(AttachmentKind::Image, "arch.png", 120_000),
        sample_attachment(AttachmentKind::File, "diff.rs", 4_000),
    ];

    let large_model = calculate_context_budget(
        Some("You are a Rust systems engineer."),
        &path,
        "Can you benchmark it?",
        &attachments,
        200_000,
    );
    assert!(large_model.breakdown.system_tokens > 0);
    assert!(large_model.breakdown.history_tokens > 0);
    assert!(large_model.breakdown.attachment_tokens > 1_000);
    assert!(large_model.breakdown.draft_tokens > 0);
    assert_eq!(large_model.used_tokens, large_model.breakdown.total());
    assert_eq!(large_model.status, BudgetStatus::Healthy);

    // Switching to a tiny 1k local context window immediately flips status to Critical.
    let small_model = calculate_context_budget(
        Some("You are a Rust systems engineer."),
        &path,
        "Can you benchmark it?",
        &attachments,
        1_000,
    );
    assert_eq!(small_model.used_tokens, large_model.used_tokens);
    assert_eq!(small_model.status, BudgetStatus::Critical);
    assert!(small_model.is_over_budget());
}

#[test]
fn branch_compaction_keeps_system_pinned_and_recent_turns_deterministically() {
    let conv = ConversationId::new();
    let sys = make_turn(conv, Role::System, "System persona rules.");
    let m1 = make_turn(
        conv,
        Role::User,
        "Turn 1: initial question about architecture.",
    );
    let m2 = make_turn(
        conv,
        Role::Assistant,
        "Turn 2: pinned critical ADR decision.",
    );
    let m3 = make_turn(conv, Role::User, "Turn 3: follow-up details.");
    let m4 = make_turn(conv, Role::Assistant, "Turn 4: long explanation text.");
    let m5 = make_turn(conv, Role::User, "Turn 5: recent question.");
    let m6 = make_turn(conv, Role::Assistant, "Turn 6: recent answer.");

    let path = vec![&sys, &m1, &m2, &m3, &m4, &m5, &m6];
    let pinned = vec![m2.id];
    let config = CompactionConfig {
        keep_recent_turns: 2,
        target_utilization_pct: 50.0,
        summary_token_reserve: 16,
        min_compact_messages: 2,
    };

    let plan = plan_branch_compaction(&path, &pinned, &config);
    assert!(plan.should_compact());
    assert_eq!(plan.preserved_system_messages, vec![sys.id]);
    assert_eq!(plan.preserved_pinned_messages, vec![m2.id]);
    assert_eq!(plan.messages_to_summarize, vec![m1.id, m3.id, m4.id]);
    assert_eq!(plan.preserved_recent_messages, vec![m5.id, m6.id]);
    assert!(plan.tokens_to_compact > 0);

    // Re-running yields identical deterministic plan.
    let plan2 = plan_branch_compaction(&path, &pinned, &config);
    assert_eq!(plan, plan2);

    // Summarization prompt includes all targeted turns.
    let prompt = build_compaction_prompt(&[&m1, &m3, &m4]);
    assert!(prompt.contains("Key Decisions"));
    assert!(prompt.contains("Turn 1"));
    assert!(prompt.contains("Turn 4"));
}

#[test]
fn branch_compaction_noop_when_insufficient_eligible_turns() {
    let conv = ConversationId::new();
    let sys = make_turn(conv, Role::System, "System");
    let u1 = make_turn(conv, Role::User, "Hello");
    let a1 = make_turn(conv, Role::Assistant, "World");
    let path = vec![&sys, &u1, &a1];

    let plan = plan_branch_compaction(&path, &[], &CompactionConfig::default());
    assert!(!plan.should_compact());
    assert!(plan.messages_to_summarize.is_empty());
    assert_eq!(plan.estimated_tokens_after, plan.tokens_before);
    assert_eq!(plan.estimated_tokens_saved, 0);
}

#[test]
fn branch_compaction_for_budget_selects_minimal_prefix_to_meet_target() {
    let conv = ConversationId::new();
    let filler = "word ".repeat(80);
    let turns: Vec<Message> = (0..10)
        .map(|i| {
            let role = if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            make_turn(conv, role, &format!("Turn {i}: {filler}"))
        })
        .collect();
    let refs: Vec<&Message> = turns.iter().collect();

    let cfg = CompactionConfig {
        keep_recent_turns: 2,
        target_utilization_pct: 50.0,
        summary_token_reserve: 40,
        min_compact_messages: 2,
    };

    // Huge context window -> already under 50% target -> no compaction needed.
    let ample = plan_branch_compaction_for_budget(&refs, &[], 100_000, &cfg);
    assert!(!ample.should_compact());

    // Tight context window -> compacts oldest turns until projected <= 50% of limit.
    let total_tokens = ample.tokens_before;
    let tight_limit = total_tokens; // currently 100% utilized, target is 50%
    let tight = plan_branch_compaction_for_budget(&refs, &[], tight_limit, &cfg);
    assert!(tight.should_compact());
    assert!(tight.messages_to_summarize.len() >= 2);
    assert!(tight.messages_to_summarize.len() <= 8);
    assert!(tight.estimated_tokens_after <= tight_limit / 2);
    // Selected messages are strictly the oldest chronological prefix.
    for (idx, id) in tight.messages_to_summarize.iter().enumerate() {
        assert_eq!(*id, turns[idx].id);
    }
}

#[test]
fn auto_title_strips_markdown_fenced_code_and_urls_and_title_cases() {
    let messy = "\
## Please help me debug **async** `tokio::select` deadlock!
Check https://example.com/docs/tokio and [this guide](https://rust-lang.org/book):
![diagram](https://img.example.com/flow.png)
```rust
fn main() {
    panic!(\"should never appear in title\");
}
```";

    let title = generate_auto_title(messy);
    assert!(title.chars().count() <= DEFAULT_AUTO_TITLE_MAX_CHARS);
    assert!(!title.contains("https://"));
    assert!(!title.contains("panic"));
    assert!(!title.contains("**"));
    assert!(!title.contains('#'));
    assert!(!title.contains('`'));
    assert_eq!(title, "Debug Async tokio::select Deadlock");
}

#[test]
fn auto_title_preserves_acronyms_camel_case_and_enforces_52_char_cap() {
    let prompt = "Can you optimize sqlite fts and gpui api for ConversationTree search across huge local repositories with zero latency?";
    let title = generate_auto_title(prompt);
    assert!(
        title.chars().count() <= 52,
        "title exceeded 52 chars ({}): {title}",
        title.chars().count()
    );
    assert!(title.contains("SQLite"));
    assert!(title.contains("FTS"));
    assert!(title.contains("GPUI"));
    assert!(title.contains("API"));
    assert!(title.ends_with('…'));

    let camel_prompt = "Refactor ConversationTree sibling switching in gpui";
    let camel_title = generate_auto_title(camel_prompt);
    assert_eq!(
        camel_title,
        "Refactor ConversationTree Sibling Switching in GPUI"
    );
    assert!(camel_title.chars().count() <= 52);

    // Deterministic output across repeated calls.
    assert_eq!(title, generate_auto_title(prompt));
}

#[test]
fn auto_title_fallbacks_cleanly_on_empty_url_only_and_unicode_prompts() {
    assert_eq!(generate_auto_title(""), FALLBACK_CONVERSATION_TITLE);
    assert_eq!(
        generate_auto_title("   \n\t  "),
        FALLBACK_CONVERSATION_TITLE
    );
    assert_eq!(
        generate_auto_title("https://example.com/only-a-url"),
        FALLBACK_CONVERSATION_TITLE
    );
    assert_eq!(
        generate_auto_title("```rust\nlet x = 1;\n```"),
        FALLBACK_CONVERSATION_TITLE
    );

    // Unicode / CJK prompt truncates cleanly on char boundaries without panicking.
    let cjk = "日本語のテキスト検索エンジンを最適化するためのインデックス設計とメモリ使用量の削減方法について教えてください";
    let cjk_title = generate_auto_title_with_max_chars(cjk, 20);
    assert!(cjk_title.chars().count() <= 20);
    assert!(!cjk_title.is_empty());
}

#[test]
fn auto_title_never_splits_grapheme_clusters() {
    for (cluster, repeats) in [
        ("👨\u{200d}👩\u{200d}👧\u{200d}👦", 60),
        ("🇯🇵", 80),
        ("👍🏽", 80),
        ("日\u{3099}", 80),
    ] {
        assert_eq!(
            generate_auto_title(&cluster.repeat(repeats)),
            format!("{}…", cluster.repeat(DEFAULT_AUTO_TITLE_MAX_CHARS - 1))
        );
        // A run that fits by user-perceived length is kept whole.
        assert_eq!(generate_auto_title(&cluster.repeat(12)), cluster.repeat(12));
    }

    let accented = generate_auto_title(&"e\u{301}".repeat(80));
    assert!(accented.ends_with("e\u{301}…"), "{accented:?}");

    // Word-boundary truncation measures the same unit.
    let words = vec!["e\u{301}e\u{301}e\u{301}"; 30].join(" ");
    let title = generate_auto_title(&words);
    assert!(title.ends_with("e\u{301}…"), "{title:?}");
    assert_eq!(title.split(' ').count(), 13);
}

#[test]
fn auto_title_strips_inline_code_statements_and_html_tags() {
    let prompt = "<div>Fix error</div> when running `let x = foo(); bar(x);` in postgres";
    let title = generate_auto_title(prompt);
    assert!(!title.contains("<div>"));
    assert!(!title.contains("foo()"));
    assert!(title.contains("Postgres"));
    assert!(title.chars().count() <= DEFAULT_AUTO_TITLE_MAX_CHARS);
}

#[test]
fn spend_guardrail_evaluates_ok_soft_and_hard_limits_with_projection() {
    let guard = SpendGuardrail::from_budget_ratio(25.0, 0.80);
    assert!((guard.soft_limit_usd - 20.0).abs() < 1e-9);
    assert!((guard.hard_limit_usd - 25.0).abs() < 1e-9);

    let ok = guard.evaluate(SpendScope::Monthly, 12.50, 0.50);
    assert_eq!(ok.status, SpendStatus::Ok);
    assert!(!ok.should_warn);
    assert!(!ok.should_block);
    assert!((ok.utilization_pct - 52.0).abs() < 1e-6);
    assert!((ok.remaining_before_hard_usd - 12.0).abs() < 1e-6);

    // Projected turn pushes spend from $19.80 -> $20.10 (crosses $20 soft limit).
    let soft = guard.evaluate(SpendScope::Monthly, 19.80, 0.30);
    assert_eq!(soft.status, SpendStatus::SoftLimitReached);
    assert!(soft.should_warn);
    assert!(!soft.should_block);

    // Exact $25.00 hits hard limit cleanly despite floating-point representation.
    let hard = guard.evaluate(SpendScope::Monthly, 24.70, 0.30);
    assert_eq!(hard.status, SpendStatus::HardLimitReached);
    assert!(hard.should_warn);
    assert!(hard.should_block);
    assert_eq!(hard.remaining_before_hard_usd, 0.0);
}

#[test]
fn spend_guardrail_transition_fires_once_per_threshold_crossing() {
    let guard = SpendGuardrail::new(20.0, 25.0);

    // Staying below soft limit -> no crossing.
    let t1 = guard.evaluate_transition(SpendScope::Monthly, 5.0, 15.0);
    assert_eq!(t1.newly_crossed, None);

    // Crossing 80% ($20) -> fires SoftLimitReached once.
    let t2 = guard.evaluate_transition(SpendScope::Monthly, 19.5, 20.5);
    assert_eq!(t2.newly_crossed, Some(SpendStatus::SoftLimitReached));

    // Subsequent spend still in [20, 25) -> does NOT re-fire.
    let t3 = guard.evaluate_transition(SpendScope::Monthly, 20.5, 23.0);
    assert_eq!(t3.newly_crossed, None);
    assert_eq!(t3.status, SpendStatus::SoftLimitReached);

    // Crossing 100% ($25) -> fires HardLimitReached once.
    let t4 = guard.evaluate_transition(SpendScope::Monthly, 23.0, 25.2);
    assert_eq!(t4.newly_crossed, Some(SpendStatus::HardLimitReached));

    // Further spend past hard limit -> does NOT re-fire.
    let t5 = guard.evaluate_transition(SpendScope::Monthly, 25.2, 28.0);
    assert_eq!(t5.newly_crossed, None);
    assert!(t5.should_block);
}

#[test]
fn spend_guardrail_combined_session_monthly_and_sanitization() {
    // NaN / negative limits sanitize safely to disabled (0.0) without panicking.
    let disabled = SpendGuardrail::new(f64::NAN, -10.0);
    let eval = disabled.evaluate(SpendScope::Session, 999.0, 10.0);
    assert_eq!(eval.status, SpendStatus::Ok);
    assert!(!eval.should_block);

    // Soft > Hard clamps soft to hard.
    let clamped = SpendGuardrail::new(50.0, 10.0);
    assert_eq!(clamped.soft_limit_usd, 10.0);
    assert_eq!(clamped.hard_limit_usd, 10.0);

    // Combined session + monthly takes the stricter status.
    let session_guard = SpendGuardrail::new(1.0, 2.0);
    let monthly_guard = SpendGuardrail::new(20.0, 25.0);
    let combined =
        evaluate_session_and_monthly_spend(&session_guard, 1.90, &monthly_guard, 5.0, 0.25);
    assert_eq!(combined.session.status, SpendStatus::HardLimitReached);
    assert_eq!(combined.monthly.status, SpendStatus::Ok);
    assert_eq!(combined.effective_status, SpendStatus::HardLimitReached);
    assert!(combined.should_block);
}

#[test]
fn context_budget_whitespace_system_and_empty_draft_contribute_zero_tokens() {
    let budget = calculate_context_budget(Some("   \n\t "), &[], "", &[], 128_000);
    assert_eq!(budget.used_tokens, 0);
    assert_eq!(budget.remaining_tokens, 128_000);
    assert_eq!(budget.utilization_pct, 0.0);
    assert_eq!(budget.status, BudgetStatus::Healthy);
    assert_eq!(budget.breakdown.system_tokens, 0);
    assert_eq!(budget.breakdown.history_tokens, 0);
    assert_eq!(budget.breakdown.attachment_tokens, 0);
    assert_eq!(budget.breakdown.draft_tokens, 0);
}

#[test]
fn branch_compaction_preserves_pinned_messages_even_among_oldest_or_tail_turns() {
    let conv = ConversationId::new();
    let t0 = make_turn(conv, Role::User, "Pinned first turn");
    let t1 = make_turn(conv, Role::Assistant, "Old unpinned 1");
    let t2 = make_turn(conv, Role::User, "Old unpinned 2");
    let t3 = make_turn(conv, Role::Assistant, "Pinned middle turn");
    let t4 = make_turn(conv, Role::User, "Recent unpinned 1");
    let t5 = make_turn(conv, Role::Assistant, "Pinned last turn");

    let path = vec![&t0, &t1, &t2, &t3, &t4, &t5];
    let pinned = vec![t0.id, t3.id, t5.id];
    let cfg = CompactionConfig {
        keep_recent_turns: 1,
        target_utilization_pct: 50.0,
        summary_token_reserve: 12,
        min_compact_messages: 2,
    };

    let plan = plan_branch_compaction(&path, &pinned, &cfg);
    assert!(plan.should_compact());
    assert_eq!(plan.preserved_pinned_messages, vec![t0.id, t3.id, t5.id]);
    assert_eq!(plan.messages_to_summarize, vec![t1.id, t2.id]);
    assert_eq!(plan.preserved_recent_messages, vec![t4.id]);
}
