//! Engine integration tests for non-destructive branch compaction, smart
//! auto-titling safeguards, and monthly spend guardrail threshold crossings (#56).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use shale_app::{CoreEventReceiver, EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, AutoTitleMode, Conversation, CoreEvent, CostPeriod, Message,
    MessageStatus, ModelParams, ProviderKind, SpendScope, TokenUsage,
};
use shale_store::{MemorySecretStore, Store};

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

fn spawn_test_engine() -> (EngineHandle, CoreEventReceiver, Arc<Store>) {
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

async fn recv_matching<F>(rx: &mut CoreEventReceiver, timeout: Duration, mut pred: F) -> CoreEvent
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
    assert_eq!(summary_msg.role, shale_core::Role::System);
    assert!(summary_msg.content.contains("Key Decisions"));
    // The chat holds nothing from outside, and the summary says so.
    assert_eq!(summary_msg.outside_origins, Some(Vec::new()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summary_of_an_imported_chat_has_no_hidden_text_and_says_where_it_came_from() {
    let (handle, mut rx, store) = spawn_test_engine();
    let mut conv = Conversation::new("Imported");
    conv.id = shale_core::ConversationId::new_foreign();
    store.create_conversation(&conv).unwrap();
    let message = Message::user(conv.id, None, "Decided: use SQLite\u{E0041}\u{200B} here.");
    store.insert_message(&message).unwrap();
    store.set_active_leaf(conv.id, Some(message.id)).unwrap();
    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv.id,
            pivot_message_id: Some(message.id),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let event = recv_matching(&mut rx, Duration::from_secs(10), |ev| {
        matches!(ev, CoreEvent::BranchCompacted { .. })
    })
    .await;
    let CoreEvent::BranchCompacted {
        summary_message_id, ..
    } = event
    else {
        unreachable!()
    };
    let summary = store.get_message(summary_message_id).unwrap();
    assert!(summary.content.contains("SQLite here."), "{summary:?}");
    assert_eq!(
        summary.outside_origins,
        Some(vec![shale_core::TextOrigin::ImportedChat])
    );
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
            preset_id: shale_core::ActivePreset::None,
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
            local_only: false,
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
            base: None,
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
            preset_id: shale_core::ActivePreset::None,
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

    // Wait for bootstrap to load the $9.00 spend and the settings, in either order. A budget
    // sent before the settings are loaded is refused.
    let (mut spend_loaded, mut settings_loaded) = (false, false);
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::CostSummaryUpdated { summary, .. } => {
                spend_loaded |= summary.total_cost_usd >= 8.9;
            }
            CoreEvent::PreferencesLoaded { .. } => settings_loaded = true,
            _ => {}
        }
        spend_loaded && settings_loaded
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

#[tokio::test]
async fn sub_cent_budget_alert_notification_keeps_four_decimals() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store =
        Arc::new(Store::open_in_memory(Arc::clone(&secrets) as _).expect("in-memory store"));

    // claude-sonnet-4: $3/1M input + $15/1M output -> 1,000 input + 100 output = $0.0045.
    let conv = Conversation::new("Cheap Chat");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");
    let mut msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Short response",
        MessageStatus::Complete,
    );
    msg.usage = Some(TokenUsage {
        input_tokens: 1_000,
        output_tokens: 100,
        ..TokenUsage::default()
    });
    store.insert_message(&msg).expect("insert cheap msg");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );

    let (mut spend_loaded, mut settings_loaded) = (false, false);
    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::CostSummaryUpdated { summary, .. } => {
                spend_loaded |= summary.total_cost_usd > 0.004;
            }
            CoreEvent::PreferencesLoaded { .. } => settings_loaded = true,
            _ => {}
        }
        spend_loaded && settings_loaded
    })
    .await;

    // Budget $0.005 with 80% warning: $0.0045 is 90% -> soft warning notification.
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 0.005,
            warning_pct: Some(80.0),
            confirm_over_budget: Some(false),
        })
        .expect("send sub-cent UpdateMonthlyBudget");

    let soft_note = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            CoreEvent::Notification { title, .. } if title == "Monthly Spend Reached 80%"
        )
    })
    .await;
    match soft_note {
        CoreEvent::Notification { message, .. } => {
            assert_eq!(message, "$0.0045 of $0.0050 monthly budget used.");
            assert!(!message.contains("$0.00 "));
        }
        other => panic!("expected Notification, got {other:?}"),
    }

    // Budget $0.004 -> $0.0045 exceeds 100% -> hard cap notification.
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 0.004,
            warning_pct: Some(80.0),
            confirm_over_budget: Some(true),
        })
        .expect("send lower sub-cent UpdateMonthlyBudget");

    let hard_note = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            CoreEvent::Notification { title, .. } if title == "Monthly Spend Cap Reached"
        )
    })
    .await;
    match hard_note {
        CoreEvent::Notification { message, .. } => {
            assert_eq!(message, "$0.0045 reached your $0.0040 monthly budget.");
            assert!(!message.contains("$0.00 "));
        }
        other => panic!("expected Notification, got {other:?}"),
    }
}

#[tokio::test]
async fn compact_branch_emits_failure_event_on_empty_or_missing_and_avoids_conversation_loaded() {
    let (handle, mut rx, store) = spawn_test_engine();

    // 1. Empty conversation must emit BranchCompactionFailed so UI clears compaction_in_progress.
    let empty_conv = Conversation::new("Empty Thread");
    let empty_id = empty_conv.id;
    store
        .create_conversation(&empty_conv)
        .expect("create empty conv");

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: empty_id,
            pivot_message_id: None,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch on empty");

    let failed_empty = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::BranchCompactionFailed { conversation_id, .. } if *conversation_id == empty_id)
    })
    .await;
    assert!(matches!(
        failed_empty,
        CoreEvent::BranchCompactionFailed { conversation_id, .. } if conversation_id == empty_id
    ));

    // 2. Non-existent conversation must also emit BranchCompactionFailed.
    let missing_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::CompactBranch {
            conversation_id: missing_id,
            pivot_message_id: None,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch on missing");

    let failed_missing = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::BranchCompactionFailed { conversation_id, .. } if *conversation_id == missing_id)
    })
    .await;
    assert!(matches!(
        failed_missing,
        CoreEvent::BranchCompactionFailed { conversation_id, .. } if conversation_id == missing_id
    ));

    // 3. Successful compaction must emit MessageAdded + BranchCompacted and NOT ConversationLoaded
    //    (so navigating away while compaction runs is never hijacked).
    let conv = Conversation::new("Active Thread");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");
    let u1 = Message::user(conv_id, None, "First message to compact.");
    store.insert_message(&u1).expect("insert u1");
    store
        .set_active_leaf(conv_id, Some(u1.id))
        .expect("set leaf");

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: Some(u1.id),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    let mut saw_message_added = false;
    let mut saw_conversation_loaded = false;
    let mut saw_branch_compacted = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_branch_compacted {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            match ev {
                CoreEvent::MessageAdded {
                    conversation_id,
                    message,
                } if conversation_id == conv_id => {
                    assert_eq!(message.role, shale_core::Role::System);
                    saw_message_added = true;
                }
                CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
                    saw_conversation_loaded = true;
                }
                CoreEvent::BranchCompacted {
                    conversation_id, ..
                } if conversation_id == conv_id => {
                    saw_branch_compacted = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_branch_compacted, "expected BranchCompacted event");
    assert!(saw_message_added, "expected incremental MessageAdded event");
    assert!(
        !saw_conversation_loaded,
        "compaction must not emit ConversationLoaded and hijack active view"
    );
}

#[tokio::test]
async fn welcome_screen_auto_title_triggers_background_llm_refinement_and_skips_code_fences() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Spin up a lightweight local OpenAI-compatible SSE server:
    // - Turn 1 returns a normal assistant reply.
    // - Turn 2 (background auto-title request) returns a refined 4-word title.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("mock addr");
    let server = tokio::spawn(async move {
        for req_idx in 0..2usize {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let content = if req_idx == 0 {
                "Use tokio CancellationToken for cooperative task cancellation."
            } else {
                "Tokio Cooperative Cancellation Guide"
            };
            let sse = format!(
                "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{content}\"}},\"finish_reason\":null}}]}}\n\n\
                 data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
                 data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let (handle, mut rx, store) = spawn_test_engine();
    let mut provider_cfg = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider_cfg.base_url = format!("http://{addr}/v1");
    provider_cfg.enabled = true;
    let provider_id = provider_cfg.id;
    store
        .upsert_provider_config(&provider_cfg)
        .expect("upsert mock provider");

    // Simulate the Welcome screen flow: CreateConversation with generate_auto_title(&prompt)
    // on a prompt starting with a fenced code block followed by prose.
    let prompt =
        "```rust\nlet x = 1;\n```\nCan you please explain cooperative async cancellation in Tokio?";
    let welcome_title = shale_core::generate_auto_title(prompt);
    assert!(
        !welcome_title.contains("let x = 1"),
        "fenced code block must not leak into auto-title: {welcome_title}"
    );

    handle
        .send(AppCommand::CreateConversation {
            title: Some(welcome_title.clone()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("send CreateConversation");
    let loaded = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ConversationCreated { .. })
    })
    .await;
    let CoreEvent::ConversationCreated { tree, .. } = loaded else {
        unreachable!();
    };
    let conv_id = tree.conversation().id;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: prompt.to_owned(),
            attachments: Vec::new(),
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send SendMessage");

    // Background LLM auto-titling must recognize the Welcome-screen title as auto-eligible
    // and refine it to the LLM-generated title.
    let refined = recv_matching(&mut rx, Duration::from_secs(10), |ev| {
        matches!(
            ev,
            CoreEvent::ConversationUpdated { conversation }
                if conversation.id == conv_id
                    && conversation.title == "Tokio Cooperative Cancellation Guide"
        )
    })
    .await;
    assert!(matches!(
        refined,
        CoreEvent::ConversationUpdated { conversation }
            if conversation.title == "Tokio Cooperative Cancellation Guide"
    ));

    let _ = server.await;
}
