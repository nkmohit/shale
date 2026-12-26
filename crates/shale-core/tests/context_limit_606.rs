#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_core::{
    AppPreferences, AutoContextMode, BudgetStatus, ContextBudgetBreakdown, ContextWindowBudget,
    ConversationId, DEFAULT_AUTO_COMPACT_THRESHOLD_PCT, ImageTokenRule,
    MAX_AUTO_COMPACT_THRESHOLD_PCT, MIN_AUTO_COMPACT_THRESHOLD_PCT, Message, MessageId, Role,
    trim_history_to_context_window,
};

#[test]
fn for_unknown_window_stays_healthy_without_fabricated_limit() {
    let breakdown = ContextBudgetBreakdown {
        history_tokens: 12_000,
        ..ContextBudgetBreakdown::default()
    };
    let budget = ContextWindowBudget::for_unknown_window(breakdown, 0);
    assert_eq!(budget.used_tokens, 12_000);
    assert_eq!(budget.limit_tokens, 0);
    assert_eq!(budget.remaining_tokens, 0);
    assert_eq!(budget.utilization_pct, 0.0);
    assert_eq!(budget.status, BudgetStatus::Healthy);
}

#[test]
fn auto_context_preferences_default_and_clamp() {
    let decoded = AppPreferences::decode_stored("{}");
    assert!(decoded.unreadable_fields.is_empty());
    assert_eq!(decoded.preferences.auto_context_mode, AutoContextMode::Off);
    assert_eq!(
        decoded.preferences.auto_compact_threshold_pct,
        DEFAULT_AUTO_COMPACT_THRESHOLD_PCT
    );

    let mut low = AppPreferences {
        auto_context_mode: AutoContextMode::AutoCompact,
        auto_compact_threshold_pct: 10,
        ..AppPreferences::default()
    };
    low.sanitize();
    assert_eq!(
        low.auto_compact_threshold_pct,
        MIN_AUTO_COMPACT_THRESHOLD_PCT
    );

    let mut high = AppPreferences {
        auto_context_mode: AutoContextMode::DropOldest,
        auto_compact_threshold_pct: 250,
        ..AppPreferences::default()
    };
    high.sanitize();
    assert_eq!(
        high.auto_compact_threshold_pct,
        MAX_AUTO_COMPACT_THRESHOLD_PCT
    );
}

#[test]
fn trim_history_preserves_system_first_user_pinned_and_latest_and_drops_orphaned_tools() {
    let conv = ConversationId::new();
    let sys = Message::system(conv, None, "Always be concise.");
    let first_user = Message::user(conv, Some(sys.id), "Initial goal message.");
    let old_asst = Message::assistant(
        conv,
        Some(first_user.id),
        shale_core::ProviderKind::OpenAi,
        "gpt-4o",
        "old assistant reply ".repeat(80),
        shale_core::MessageStatus::Complete,
    );
    let old_tool = Message::tool(conv, Some(old_asst.id), "tool output ".repeat(80));
    let pinned_user = Message::user(conv, Some(old_tool.id), "Important pinned constraint.");
    let mid_user = Message::user(conv, Some(pinned_user.id), "middle turn ".repeat(80));
    let latest_user = Message::user(conv, Some(mid_user.id), "Current question.");

    let pinned_ids: Vec<MessageId> = vec![pinned_user.id];
    let history = vec![
        sys.clone(),
        first_user.clone(),
        old_asst,
        old_tool,
        pinned_user.clone(),
        mid_user,
        latest_user.clone(),
    ];
    let rule = ImageTokenRule::default();

    // Limit = 0 (unknown context window) never drops anything.
    let unknown = trim_history_to_context_window(&history, &pinned_ids, 0, 0, rule);
    assert_eq!(unknown.dropped_count, 0);
    assert_eq!(unknown.messages.len(), history.len());

    // Generous limit keeps everything untouched.
    let fits = trim_history_to_context_window(&history, &pinned_ids, 100_000, 0, rule);
    assert_eq!(fits.dropped_count, 0);
    assert_eq!(fits.messages.len(), history.len());

    // Tight limit drops old_asst + orphaned old_tool + mid_user, keeping protected messages.
    let trimmed = trim_history_to_context_window(&history, &pinned_ids, 150, 0, rule);
    let kept_ids: Vec<MessageId> = trimmed.messages.iter().map(|m| m.id).collect();
    assert_eq!(trimmed.dropped_count, 3);
    assert_eq!(
        kept_ids,
        vec![sys.id, first_user.id, pinned_user.id, latest_user.id]
    );
    assert!(trimmed.messages.iter().all(|m| m.role != Role::Tool));
}
