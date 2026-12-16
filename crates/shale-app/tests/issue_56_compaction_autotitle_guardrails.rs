//! Engine integration tests for non-destructive branch compaction, smart
//! auto-titling safeguards, and monthly spend guardrail threshold crossings (#56).

use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, AutoTitleMode, Conversation, CoreEvent, CostPeriod, Message,
    MessageStatus, ModelParams, ProviderKind, SpendScope, TokenUsage,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

fn spawn_test_engine() -> (EngineHandle, mpsc::UnboundedReceiver<CoreEvent>, Arc<Store>) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store =
        Arc::new(Store::open_in_memory(Arc::clone(&secrets) as _).expect("in-memory store"));
    let (handle, rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    (handle, rx, store)
}

async fn recv_matching<F>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> CoreEvent
where
    F: FnMut(&CoreEvent) -> bool,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

#[tokio::test]
async fn compact_branch_preserves_original_branch_and_lowers_active_tokens() {
    let (handle, mut rx, store) = spawn_test_engine();

    let conv = Conversation::new("Long Architecture Thread");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    let mut parent = None;
    let mut original_ids = Vec::new();
    for i in 0..6 {
        let user = Message::user(
            conv_id,
            parent,
            format!(
                "Turn {i}: Let us carefully evaluate the memory footprint, SQLite WAL checkpoints, and GPUI scroll virtualization invariants. {}",
                "detailed technical analysis ".repeat(40)
            ),
        );
        store.insert_message(&user).expect("insert user");
        original_ids.push(user.id);

        let assistant = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            format!(
                "Response {i}: We decided to keep single-pass O(N) token accounting and isolate all I/O off the UI thread. {}",
                "implementation decision summary ".repeat(40)
            ),
            MessageStatus::Complete,
        );
        store.insert_message(&assistant).expect("insert assistant");
        original_ids.push(assistant.id);
        parent = Some(assistant.id);
    }
    store
        .set_active_leaf(conv_id, parent)
        .expect("set active leaf");

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: parent,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    let compacted_event = recv_matching(&mut rx, Duration::from_secs(10), |ev| {
        matches!(ev, CoreEvent::BranchCompacted { conversation_id, .. } if *conversation_id == conv_id)
    })
    .await;

    let CoreEvent::BranchCompacted {
        summary_message_id,
        compacted_count,
        tokens_before,
        tokens_after,
        ..
    } = compacted_event
    else {
        unreachable!();
    };

    assert_eq!(compacted_count, 12);
    assert!(
        tokens_after < tokens_before,
        "compacted branch should reduce estimated tokens ({tokens_before} -> {tokens_after})"
    );

    // Reload from SQLite and verify 100% of original branch messages are preserved intact.
    let reloaded = store.load_tree(conv_id).expect("reload tree");
    for orig_id in &original_ids {
        assert!(
            reloaded.get(*orig_id).is_some(),
            "original message {orig_id} must remain preserved in SQLite"
        );
    }
    assert_eq!(
        reloaded.conversation().active_leaf,
        Some(summary_message_id)
    );
    assert_eq!(reloaded.active_path(summary_message_id).len(), 1);
    let summary_msg = reloaded
        .get(summary_message_id)
        .expect("summary msg exists");
    assert!(summary_msg.content.contains("Key Decisions"));
}

#[tokio::test]
async fn auto_titling_skips_manually_renamed_conversations_and_falls_back_on_regenerate() {
    let (handle, mut rx, store) = spawn_test_engine();

    let conv = Conversation::new("New Chat");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    // 1. User manually renames the conversation.
    handle
        .send(AppCommand::RenameConversation {
            conversation_id: conv_id,
            title: "My Custom Manual Title".into(),
        })
        .expect("send RenameConversation");
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ConversationUpdated { conversation } if conversation.id == conv_id && conversation.title == "My Custom Manual Title")
    })
    .await;

    // 2. Sending a message must NOT overwrite the manually renamed title.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Please explain how Rust borrow checking works with lifetimes.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send SendMessage");

    // Wait for StreamError (since no API key is configured in test store).
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::StreamError { conversation_id, .. } if *conversation_id == conv_id)
    })
    .await;

    let after_send = store.get_conversation(conv_id).expect("get conv");
    assert_eq!(after_send.title, "My Custom Manual Title");

    // 3. Explicit RegenerateTitle gracefully falls back to clean deterministic title when offline.
    handle
        .send(AppCommand::RegenerateTitle {
            conversation_id: conv_id,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
        })
        .expect("send RegenerateTitle");
    let updated = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ConversationUpdated { conversation } if conversation.id == conv_id && conversation.title != "My Custom Manual Title")
    })
    .await;
    let CoreEvent::ConversationUpdated { conversation } = updated else {
        unreachable!();
    };
    assert!(
        conversation.title.contains("Rust") || conversation.title.contains("Borrow"),
        "expected cleaned heuristic fallback title, got {:?}",
        conversation.title
    );

    // 4. AutoTitleMode::Off skips automatic titling on new conversations.
    handle
        .send(AppCommand::SavePreferences {
            preferences: AppPreferences {
                auto_title_mode: AutoTitleMode::Off,
                ..AppPreferences::default()
            },
        })
        .expect("send SavePreferences");
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PreferencesLoaded { preferences } if preferences.auto_title_mode == AutoTitleMode::Off)
    })
    .await;

    let untitled = Conversation::new("New Chat");
    let untitled_id = untitled.id;
    store
        .create_conversation(&untitled)
        .expect("create untitled");
    handle
        .send(AppCommand::SendMessage {
            conversation_id: untitled_id,
            parent_id: None,
            content: "Design a distributed consensus protocol in Rust".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send untitled SendMessage");
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::StreamError { conversation_id, .. } if *conversation_id == untitled_id)
    })
    .await;
    assert_eq!(
        store
            .get_conversation(untitled_id)
            .expect("get untitled")
            .title,
        "New Chat"
    );
}

#[tokio::test]
async fn spend_guardrail_emits_single_event_per_threshold_crossing() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store =
        Arc::new(Store::open_in_memory(Arc::clone(&secrets) as _).expect("in-memory store"));

    // Seed a conversation with an assistant message costing ~$9.00 BEFORE spawning the engine
    // (claude-sonnet-4: $3/1M input + $15/1M output -> 1M input + 400k output = $3 + $6 = $9.00).
    let conv = Conversation::new("Costly Chat");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");
    let mut msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Expensive response",
        MessageStatus::Complete,
    );
    msg.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 400_000,
        ..TokenUsage::default()
    });
    store.insert_message(&msg).expect("insert costly msg");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );

    // Wait for bootstrap cost summary to load the $9.00 spend.
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::CostSummaryUpdated { summary, .. } if summary.total_cost_usd >= 8.9)
    })
    .await;

    // Set budget to $10.00 with 80% warning -> $9.00 is 90% -> crosses 80% warning once.
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 10.0,
            warning_pct: Some(80.0),
            confirm_over_budget: Some(false),
        })
        .expect("send UpdateMonthlyBudget");
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PreferencesLoaded { preferences } if (preferences.monthly_budget_usd - 10.0).abs() < 1e-6)
    })
    .await;

    let soft_ev = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::BudgetThresholdCrossed { .. })
    })
    .await;
    assert!(matches!(
        soft_ev,
        CoreEvent::BudgetThresholdCrossed {
            scope: SpendScope::Monthly,
            threshold_pct: 80,
            ..
        }
    ));

    // Requesting cost summary again at the same spend must NOT emit a duplicate 80% alert.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last30Days,
        })
        .expect("send second RequestCostSummary");
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::CostSummaryUpdated { .. })
    })
    .await;
    let mut duplicate_found = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, CoreEvent::BudgetThresholdCrossed { .. }) {
            duplicate_found = true;
        }
    }
    assert!(
        !duplicate_found,
        "must not emit duplicate BudgetThresholdCrossed at the same threshold tier"
    );

    // Lowering budget to $8.00 crosses 100% hard cap once.
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 8.0,
            warning_pct: Some(80.0),
            confirm_over_budget: Some(true),
        })
        .expect("send lower UpdateMonthlyBudget");
    let hard_ev = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            CoreEvent::BudgetThresholdCrossed {
                scope: SpendScope::Monthly,
                threshold_pct: 100,
                ..
            }
        )
    })
    .await;
    assert!(matches!(
        hard_ev,
        CoreEvent::BudgetThresholdCrossed {
            threshold_pct: 100,
            ..
        }
    ));
}
