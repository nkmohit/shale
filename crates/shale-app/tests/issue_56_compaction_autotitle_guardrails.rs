//! Engine integration tests for non-destructive branch compaction, smart
//! auto-titling safeguards, and monthly spend guardrail threshold crossings (#56).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use shale_app::engine::InitialConversation;
use shale_app::{CoreEventReceiver, EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, AutoTitleMode, Conversation, ConversationId, CoreEvent, CostPeriod,
    Message, MessageStatus, ModelParams, ProviderKind, SpendScope, TokenUsage,
};
use shale_store::{MemorySecretStore, Store};

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        initial_conversation: InitialConversation::NewChat,
        ..EngineConfig::default()
    }
}

fn new_test_store() -> (Arc<Store>, Arc<MemorySecretStore>) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store =
        Arc::new(Store::open_in_memory(Arc::clone(&secrets) as _).expect("in-memory store"));
    (store, secrets)
}

fn spawn_test_engine_with(
    store: Arc<Store>,
    secrets: Arc<MemorySecretStore>,
) -> (EngineHandle, CoreEventReceiver) {
    ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    )
}

fn spawn_test_engine() -> (EngineHandle, CoreEventReceiver, Arc<Store>) {
    let (store, secrets) = new_test_store();
    let (handle, rx) = spawn_test_engine_with(Arc::clone(&store), secrets);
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

async fn recv_branch_compacted(
    rx: &mut CoreEventReceiver,
    conv_id: ConversationId,
    timeout: Duration,
) -> CoreEvent {
    let ev = recv_matching(rx, timeout, |ev| {
        matches!(
            ev,
            CoreEvent::BranchCompacted { conversation_id, .. }
                | CoreEvent::BranchCompactionFailed { conversation_id, .. }
                if *conversation_id == conv_id
        )
    })
    .await;
    if let CoreEvent::BranchCompactionFailed { reason, .. } = ev {
        panic!("unexpected BranchCompactionFailed for {conv_id}: {reason}");
    }
    ev
}

#[tokio::test]
async fn compact_branch_preserves_original_branch_and_lowers_active_tokens() {
    let (store, secrets) = new_test_store();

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

    let (handle, mut rx) = spawn_test_engine_with(Arc::clone(&store), secrets);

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

    let compacted_event = recv_branch_compacted(&mut rx, conv_id, Duration::from_secs(10)).await;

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

    assert_eq!(compacted_count, 6);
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
    let active_path = reloaded.current_active_path();
    assert_eq!(active_path.len(), 7);
    assert_eq!(active_path[0].id, summary_message_id);
    assert_eq!(active_path[0].parent_id, None);
    assert_eq!(active_path[0].role, shale_core::Role::System);
    assert!(active_path[0].content.contains("Key Decisions"));
    // The chat holds nothing from outside, and the summary says so.
    assert_eq!(active_path[0].outside_origins, Some(Vec::new()));
    // Tail copies are new nodes with identical role and content.
    for (copy, orig_id) in active_path[1..].iter().zip(&original_ids[6..]) {
        let orig = reloaded.get(*orig_id).expect("original tail message");
        assert_ne!(copy.id, orig.id);
        assert_eq!(copy.role, orig.role);
        assert_eq!(copy.content, orig.content);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summary_of_an_imported_chat_has_no_hidden_text_and_says_where_it_came_from() {
    let (store, secrets) = new_test_store();
    let mut conv = Conversation::new("Imported");
    conv.id = shale_core::ConversationId::new_foreign();
    store.create_conversation(&conv).unwrap();
    let message = Message::user(conv.id, None, "Decided: use SQLite\u{E0041}\u{200B} here.");
    store.insert_message(&message).unwrap();
    let mut parent = message.id;
    for i in 1..8 {
        let next = if i % 2 == 1 {
            Message::assistant(
                conv.id,
                Some(parent),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                format!("Reply {i}"),
                MessageStatus::Complete,
            )
        } else {
            Message::user(conv.id, Some(parent), format!("Follow-up {i}"))
        };
        store.insert_message(&next).unwrap();
        parent = next.id;
    }
    store.set_active_leaf(conv.id, Some(parent)).unwrap();
    let (handle, mut rx) = spawn_test_engine_with(Arc::clone(&store), secrets);
    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv.id,
            pivot_message_id: Some(parent),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let event = recv_branch_compacted(&mut rx, conv.id, Duration::from_secs(10)).await;
    let CoreEvent::BranchCompacted {
        summary_message_id,
        compacted_count,
        ..
    } = event
    else {
        unreachable!()
    };
    assert_eq!(compacted_count, 2);
    let summary = store.get_message(summary_message_id).unwrap();
    assert!(summary.content.contains("SQLite here."), "{summary:?}");
    assert_eq!(
        summary.outside_origins,
        Some(vec![shale_core::TextOrigin::ImportedChat])
    );
    let reloaded = store.load_tree(conv.id).unwrap();
    for msg in reloaded.current_active_path().into_iter().skip(1) {
        assert!(msg.is_imported(), "preserved copy must remain imported");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_branch_offline_summary_preserves_tools_attachments_and_reasoning() {
    use serde_json::json;
    use shale_core::{
        Attachment, AttachmentId, AttachmentKind, ToolApprovalState, ToolCallOutput,
        ToolCallRecord, encode_base64,
    };

    let (handle, mut rx, store) = spawn_test_engine();
    let mut conv = Conversation::new("Imported Tools");
    conv.id = shale_core::ConversationId::new_foreign();
    store.create_conversation(&conv).unwrap();

    let mut user = Message::user(conv.id, None, "");
    let log_text = "line 120: disk quota exceeded";
    let bin_b64 = encode_base64(b"\x00\x01binary-blob");
    let img_b64 = encode_base64(b"\x89PNG\r\n\x1a\npng-bytes");
    user.attachments = vec![
        Attachment {
            id: AttachmentId::new(),
            name: "app.log".into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::File,
            size_bytes: log_text.len() as u64,
            path: Some("/var/private/app.log".into()),
            data_base64: Some(encode_base64(log_text.as_bytes())),
            blob_sha256: None,
        },
        Attachment {
            id: AttachmentId::new(),
            name: "dump.bin".into(),
            mime_type: "application/octet-stream".into(),
            kind: AttachmentKind::File,
            size_bytes: 13,
            path: Some("/var/private/dump.bin".into()),
            data_base64: Some(bin_b64.clone()),
            blob_sha256: None,
        },
        Attachment {
            id: AttachmentId::new(),
            name: "graph.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 17,
            path: Some("/var/private/graph.png".into()),
            data_base64: Some(img_b64.clone()),
            blob_sha256: None,
        },
    ];
    store.insert_message(&user).unwrap();

    let mut assistant = Message::assistant(
        conv.id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Complete,
    );
    assistant.reasoning = Some("Inspecting quota\u{E0041}\u{200B} alert.".into());
    let mut call = ToolCallRecord::pending("fs", "read_file", json!({"path": "app.log"}));
    call.approval = ToolApprovalState::Approved;
    call.output = Some(ToolCallOutput {
        content: "SECRET_VALUE\u{202E}".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    assistant.tool_calls.push(call);
    store.insert_message(&assistant).unwrap();
    let mut parent = assistant.id;
    for i in 1..=6 {
        let next = if i % 2 == 1 {
            Message::user(conv.id, Some(parent), format!("Follow-up {i}"))
        } else {
            Message::assistant(
                conv.id,
                Some(parent),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                format!("Reply {i}"),
                MessageStatus::Complete,
            )
        };
        store.insert_message(&next).unwrap();
        parent = next.id;
    }
    store.set_active_leaf(conv.id, Some(parent)).unwrap();

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv.id,
            pivot_message_id: Some(parent),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let event = recv_branch_compacted(&mut rx, conv.id, Duration::from_secs(10)).await;
    let CoreEvent::BranchCompacted {
        summary_message_id,
        compacted_count,
        ..
    } = event
    else {
        unreachable!()
    };
    assert_eq!(compacted_count, 2);

    let summary = store.get_message(summary_message_id).unwrap();
    assert!(summary.content.contains("SECRET_VALUE"), "{summary:?}");
    assert!(
        summary.content.contains("line 120: disk quota exceeded"),
        "{summary:?}"
    );
    assert!(
        summary.content.contains("[image: graph.png]"),
        "{summary:?}"
    );
    assert!(
        summary.content.contains("Inspecting quota alert."),
        "{summary:?}"
    );
    assert!(!summary.content.contains("/var/private"), "{summary:?}");
    assert!(!summary.content.contains(&bin_b64), "{summary:?}");
    assert!(!summary.content.contains(&img_b64), "{summary:?}");
    assert!(!summary.content.contains('\u{E0041}'), "{summary:?}");
    assert!(!summary.content.contains('\u{200B}'), "{summary:?}");
    assert!(!summary.content.contains('\u{202E}'), "{summary:?}");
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
    let mut parent = u1.id;
    for i in 1..8 {
        let next = if i % 2 == 1 {
            Message::assistant(
                conv_id,
                Some(parent),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                format!("Reply {i}"),
                MessageStatus::Complete,
            )
        } else {
            Message::user(conv_id, Some(parent), format!("Follow-up {i}"))
        };
        store.insert_message(&next).expect("insert message");
        parent = next.id;
    }
    store
        .set_active_leaf(conv_id, Some(parent))
        .expect("set leaf");

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: Some(parent),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    let mut message_added_count = 0usize;
    let mut saw_system_summary = false;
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
                    if message_added_count == 0 {
                        assert_eq!(message.role, shale_core::Role::System);
                        saw_system_summary = true;
                    }
                    message_added_count += 1;
                }
                CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
                    saw_conversation_loaded = true;
                }
                CoreEvent::BranchCompacted {
                    conversation_id,
                    compacted_count,
                    ..
                } if conversation_id == conv_id => {
                    assert_eq!(compacted_count, 2);
                    saw_branch_compacted = true;
                }
                CoreEvent::BranchCompactionFailed {
                    conversation_id,
                    reason,
                } if conversation_id == conv_id => {
                    panic!("unexpected BranchCompactionFailed for {conv_id}: {reason}");
                }
                _ => {}
            }
        }
    }
    assert!(saw_branch_compacted, "expected BranchCompacted event");
    assert!(saw_system_summary, "expected system summary MessageAdded");
    assert_eq!(
        message_added_count, 7,
        "expected summary + 6 preserved MessageAdded events"
    );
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

#[tokio::test]
async fn compact_branch_20_messages_keeps_last_6_verbatim_and_summarizes_14() {
    let (store, secrets) = new_test_store();

    let conv = Conversation::new("Twenty Message Branch");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    let mut parent = None;
    let mut originals = Vec::new();
    for i in 0..20 {
        let msg = if i % 2 == 0 {
            Message::user(conv_id, parent, format!("Message {i}: user prompt"))
        } else {
            let mut reply = Message::assistant(
                conv_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                format!("Message {i}: assistant reply with code block"),
                MessageStatus::Complete,
            );
            reply.usage = Some(TokenUsage {
                input_tokens: 1_000,
                output_tokens: 500,
                ..TokenUsage::default()
            });
            reply
        };
        store.insert_message(&msg).expect("insert message");
        parent = Some(msg.id);
        originals.push(msg);
    }
    store
        .set_active_leaf(conv_id, parent)
        .expect("set active leaf");

    let spend_before = store
        .compute_cost_summary_since(None)
        .expect("cost summary before");

    let (handle, mut rx) = spawn_test_engine_with(Arc::clone(&store), secrets);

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

    let ev = recv_branch_compacted(&mut rx, conv_id, Duration::from_secs(10)).await;
    let CoreEvent::BranchCompacted {
        summary_message_id,
        compacted_count,
        ..
    } = ev
    else {
        unreachable!();
    };

    assert_eq!(compacted_count, 14);

    let reloaded = store.load_tree(conv_id).expect("reload tree");
    let active_path = reloaded.current_active_path();
    assert_eq!(active_path.len(), 7);
    assert_eq!(active_path[0].id, summary_message_id);
    assert_eq!(active_path[0].parent_id, None);
    assert_eq!(active_path[0].role, shale_core::Role::System);
    assert!(
        active_path[0].content.contains("14 earlier messages"),
        "summary should only cover the 14 older messages, got: {}",
        active_path[0].content
    );
    assert!(!active_path[0].content.contains("Message 19:"));

    for (idx, (copy, orig)) in active_path[1..].iter().zip(&originals[14..]).enumerate() {
        assert_ne!(copy.id, orig.id, "tail message {idx} must be a new node");
        assert_eq!(copy.role, orig.role);
        assert_eq!(copy.content, orig.content);
        assert_eq!(copy.usage, orig.usage);
        assert!(
            reloaded.get(orig.id).is_some(),
            "original tail message {} must stay in Branch Map",
            orig.id
        );
    }

    let spend_after = store
        .compute_cost_summary_since(None)
        .expect("cost summary after");
    assert_eq!(
        spend_after.total_requests, spend_before.total_requests,
        "copying preserved messages must not double-count spend in usage_ledger"
    );
    assert!((spend_after.total_cost_usd - spend_before.total_cost_usd).abs() < 1e-9);
}

#[tokio::test]
async fn compact_branch_reports_nothing_to_compact_when_too_short_or_all_system() {
    let (store, secrets) = new_test_store();

    // 1. Short branch (6 messages <= keep_recent_turns)
    let short_conv = Conversation::new("Short Branch");
    let short_id = short_conv.id;
    store.create_conversation(&short_conv).expect("create conv");
    let mut parent = None;
    for i in 0..6 {
        let msg = if i % 2 == 0 {
            Message::user(short_id, parent, format!("Short {i}"))
        } else {
            Message::assistant(
                short_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                format!("Reply {i}"),
                MessageStatus::Complete,
            )
        };
        store.insert_message(&msg).expect("insert msg");
        parent = Some(msg.id);
    }
    store.set_active_leaf(short_id, parent).expect("set leaf");

    // 2. All-system branch (10 System messages)
    let sys_conv = Conversation::new("All System Branch");
    let sys_id = sys_conv.id;
    store.create_conversation(&sys_conv).expect("create conv");
    let mut sys_parent = None;
    for i in 0..10 {
        let msg = Message::system(sys_id, sys_parent, format!("System note {i}"));
        store.insert_message(&msg).expect("insert system msg");
        sys_parent = Some(msg.id);
    }
    store.set_active_leaf(sys_id, sys_parent).expect("set leaf");

    let (handle, mut rx) = spawn_test_engine_with(Arc::clone(&store), secrets);

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: short_id,
            pivot_message_id: parent,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::BranchCompactionFailed { conversation_id, .. } if *conversation_id == short_id)
    })
    .await;
    let _ = recv_matching(
        &mut rx,
        Duration::from_secs(5),
        |ev| matches!(ev, CoreEvent::Notification { title, .. } if title == "Nothing to compact"),
    )
    .await;
    assert_eq!(store.load_tree(short_id).expect("reload").len(), 6);

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: sys_id,
            pivot_message_id: sys_parent,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    let _ = recv_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::BranchCompactionFailed { conversation_id, .. } if *conversation_id == sys_id)
    })
    .await;
    let _ = recv_matching(
        &mut rx,
        Duration::from_secs(5),
        |ev| matches!(ev, CoreEvent::Notification { title, .. } if title == "Nothing to compact"),
    )
    .await;
    assert_eq!(store.load_tree(sys_id).expect("reload").len(), 10);
}

#[tokio::test]
async fn repeated_compaction_preserves_prior_system_summary() {
    let (store, secrets) = new_test_store();

    let conv = Conversation::new("Repeated Compaction");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    let prior_summary = Message::system(conv_id, None, "Earlier system summary");
    store
        .insert_message(&prior_summary)
        .expect("insert prior summary");
    let mut parent = Some(prior_summary.id);
    let mut non_system_contents = Vec::new();
    for i in 0..20 {
        let content = format!("Turn message {i}");
        let msg = if i % 2 == 0 {
            Message::user(conv_id, parent, content.clone())
        } else {
            Message::assistant(
                conv_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                content.clone(),
                MessageStatus::Complete,
            )
        };
        store.insert_message(&msg).expect("insert msg");
        parent = Some(msg.id);
        non_system_contents.push(content);
    }
    store.set_active_leaf(conv_id, parent).expect("set leaf");

    let (handle, mut rx) = spawn_test_engine_with(Arc::clone(&store), secrets);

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

    let ev = recv_branch_compacted(&mut rx, conv_id, Duration::from_secs(10)).await;
    let CoreEvent::BranchCompacted {
        summary_message_id,
        compacted_count,
        ..
    } = ev
    else {
        unreachable!();
    };
    assert_eq!(compacted_count, 14);

    let reloaded = store.load_tree(conv_id).expect("reload");
    let path = reloaded.current_active_path();
    assert_eq!(path.len(), 8);
    assert_eq!(path[0].id, summary_message_id);
    assert_eq!(path[1].role, shale_core::Role::System);
    assert_eq!(path[1].content, "Earlier system summary");
    assert_ne!(path[1].id, prior_summary.id);
    let tail_contents: Vec<&str> = path[2..].iter().map(|m| m.content.as_str()).collect();
    assert_eq!(
        tail_contents,
        non_system_contents[14..]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}
