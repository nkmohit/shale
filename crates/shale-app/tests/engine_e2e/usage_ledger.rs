//! Issue #465: monthly spend covers every billed request and survives deletion.

use shale_core::usage_by_day::{USAGE_CSV_HEADER, UsageByDay, UsageTotals};

use super::helpers::*;
use super::*;

const MODEL: &str = "gpt-4o";

struct Harness {
    handle: shale_app::EngineHandle,
    rx: shale_app::CoreEventReceiver,
    store: Arc<Store>,
    mock: shale_bench::MockServerHandle,
}

async fn spawn(tokens_per_sec: f64, tokens: usize) -> Harness {
    spawn_with(test_engine_config(), tokens_per_sec, tokens).await
}

async fn spawn_with(config: EngineConfig, tokens_per_sec: f64, tokens: usize) -> Harness {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(tokens_per_sec, 5, tokens))
        .await
        .expect("spawn mock server");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        config,
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock.base_url_v1(), ProviderKind::OpenAi)
        .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: ProviderKind::OpenAi.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-ledger-465"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAi) => Some(()),
        _ => None,
    })
    .await;
    Harness {
        handle,
        rx,
        store,
        mock,
    }
}

impl Harness {
    /// Waits for the engine to publish a monthly summary with `requests` entries.
    async fn monthly_with_requests(&mut self, requests: u64) -> shale_core::CostSummary {
        recv_until(&mut self.rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::CostSummaryUpdated {
                monthly_summary: Some(monthly),
                ..
            } if monthly.total_requests == requests => Some(monthly),
            _ => None,
        })
        .await
    }

    /// Asks the engine to recompute the monthly summary from the database.
    async fn requested_monthly(&mut self) -> shale_core::CostSummary {
        self.handle
            .send(AppCommand::RequestCostSummary {
                period: CostPeriod::ThisMonth,
            })
            .unwrap();
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::CostSummaryUpdated {
                period: CostPeriod::ThisMonth,
                monthly_summary,
                ..
            } => monthly_summary,
            _ => None,
        })
        .await
    }

    async fn finish(self) {
        self.handle.shutdown();
        self.mock.shutdown().await;
    }
}

/// Saves a chat whose single reply cost $2.50.
fn seed_chat(store: &Store) -> shale_core::ConversationId {
    let conv = shale_core::Conversation::new("Ledger");
    let conv_id = conv.id;
    let mut tree = shale_core::ConversationTree::new(conv);
    let user = tree
        .insert_message(shale_core::Message::user(
            conv_id,
            None,
            "Explain how the write-ahead log is checkpointed",
        ))
        .unwrap();
    let mut reply = shale_core::Message::assistant(
        conv_id,
        Some(user),
        ProviderKind::OpenAi,
        MODEL,
        "Pages are copied back into the main database file.",
        MessageStatus::Complete,
    );
    reply.usage = Some(shale_core::TokenUsage {
        input_tokens: 1_000_000,
        ..Default::default()
    });
    tree.insert_message(reply).unwrap();
    store.save_tree(&tree).unwrap();
    conv_id
}

#[tokio::test]
async fn deleting_a_conversation_leaves_monthly_spend_unchanged() {
    let mut h = spawn(400.0, 8).await;
    let conv_id = seed_chat(&h.store);
    let before = h.requested_monthly().await;
    assert!((before.total_cost_usd - 2.5).abs() < 1e-9);

    h.handle
        .send(AppCommand::DeleteConversation {
            conversation_id: conv_id,
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationDeleted { conversation_id } if conversation_id == conv_id => {
            Some(())
        }
        _ => None,
    })
    .await;

    assert_eq!(h.requested_monthly().await, before);
    h.finish().await;
}

#[tokio::test]
async fn quick_ask_is_counted_once_even_when_promoted() {
    let mut h = spawn(400.0, 8).await;
    h.handle
        .send(AppCommand::RunQuickAsk {
            window_id: WindowId::new(),
            request_id: 1,
            prompt: "Explain Pin".into(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let usage = recv_until(&mut h.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::QuickAskCompleted { usage, .. } => Some(usage),
        CoreEvent::QuickAskError { error, .. } => panic!("quick ask failed: {error}"),
        _ => None,
    })
    .await
    .expect("mock reports usage");
    let counted = h.monthly_with_requests(1).await;
    assert!(counted.total_cost_usd > 0.0);
    assert_eq!(counted.total_usage, usage);

    h.handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: None,
            prompt: "Explain Pin".into(),
            response: "Pin prevents moves.".into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: Some(usage),
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { .. } => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(h.requested_monthly().await, counted);
    h.finish().await;
}

#[tokio::test]
async fn arena_column_preserves_usage_and_is_counted_once_when_promoted() {
    let mut h = spawn(400.0, 8).await;
    h.handle
        .send(AppCommand::RunArena {
            window_id: WindowId::new(),
            prompt: "Explain Pin".into(),
            targets: vec![shale_core::ArenaTarget {
                provider_id: None,
                provider_kind: ProviderKind::OpenAi,
                model_id: MODEL.into(),
                params: ModelParams::default(),
            }],
        })
        .unwrap();
    let (session_id, usage, latency, cost_usd, pricing) =
        recv_until(&mut h.rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::ArenaColumnFinished {
                session_id,
                usage,
                latency,
                cost_usd,
                pricing,
                status: MessageStatus::Complete,
                ..
            } => Some((session_id, usage, latency, cost_usd, pricing)),
            CoreEvent::ArenaColumnFinished {
                status: MessageStatus::Error(error),
                ..
            } => panic!("arena column failed: {error}"),
            _ => None,
        })
        .await;
    let usage = usage.expect("mock reports usage");
    let expected_cost = cost_usd.expect("gpt-4o has a built-in price");
    assert!(expected_cost > 0.0);

    let counted = h.monthly_with_requests(1).await;
    assert!((counted.total_cost_usd - expected_cost).abs() < 1e-12);
    assert_eq!(counted.total_usage, usage);

    // Reopen the persisted Arena session via OpenArenaSession before promoting.
    let window_id = WindowId::new();
    h.handle
        .send(AppCommand::OpenArenaSession {
            window_id,
            session_id,
        })
        .unwrap();
    let reopened_session = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaSessionLoaded {
            window_id: got_window_id,
            session,
            ..
        } if got_window_id == window_id && session.id == session_id => Some(*session),
        _ => None,
    })
    .await;
    let reopened_col = &reopened_session.columns[0];
    assert_eq!(reopened_col.usage, Some(usage));
    assert_eq!(reopened_col.latency, latency);
    assert_eq!(reopened_col.pricing, pricing);

    let conv_id = shale_core::ConversationId::new();
    h.handle
        .send(AppCommand::PromoteQuickAsk {
            window_id,
            conversation_id: Some(conv_id),
            prompt: reopened_session.prompt.clone(),
            response: reopened_col.content.clone(),
            reasoning: None,
            response_status: Some(reopened_col.status.clone()),
            unsent_draft: None,
            provider_id: reopened_col.provider_id,
            provider: reopened_col.provider_kind,
            model_id: reopened_col.model_id.clone(),
            model_chosen: false,
            params: reopened_col.params.clone(),
            usage: reopened_col.usage,
            latency: reopened_col.latency,
            pricing: reopened_col.pricing,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let loaded = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;

    let assistant = &loaded.current_active_path()[1];
    assert_eq!(assistant.usage, Some(usage));
    assert_eq!(assistant.latency, latency);
    assert_eq!(assistant.pricing, pricing);
    let (active_usage, active_cost) = loaded.active_path_usage_and_cost();
    assert_eq!(active_usage, usage);
    assert!((active_cost - expected_cost).abs() < 1e-12);

    // Reloading from SQLite keeps the same usage, latency, pricing, and cost.
    let reloaded = h.store.load_tree(conv_id).unwrap();
    let persisted = &reloaded.current_active_path()[1];
    assert_eq!(persisted.usage, Some(usage));
    assert_eq!(persisted.latency, latency);
    assert_eq!(persisted.pricing, pricing);
    let (persisted_usage, persisted_cost) = reloaded.active_path_usage_and_cost();
    assert_eq!(persisted_usage, usage);
    assert!((persisted_cost - expected_cost).abs() < 1e-12);

    // The ledger still counts only the Arena run.
    assert_eq!(h.requested_monthly().await, counted);
    h.finish().await;
}

#[tokio::test]
async fn arena_column_with_unknown_pricing_keeps_unknown_cost_when_promoted() {
    let mut h = spawn(400.0, 8).await;
    let usage = shale_core::TokenUsage {
        input_tokens: 120,
        output_tokens: 60,
        ..Default::default()
    };
    let latency = shale_core::ResponseLatency::from_metrics(150, 900, 60);
    let conv_id = shale_core::ConversationId::new();
    h.handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: Some(conv_id),
            prompt: "Explain Pin".into(),
            response: "Pin prevents moves.".into(),
            reasoning: None,
            response_status: Some(MessageStatus::Complete),
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: Some(usage),
            latency: Some(latency),
            pricing: Some(shale_core::ReplyPricing::Unknown),
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let loaded = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;

    let assistant = &loaded.current_active_path()[1];
    assert_eq!(assistant.usage, Some(usage));
    assert_eq!(assistant.latency, Some(latency));
    assert_eq!(assistant.pricing, Some(shale_core::ReplyPricing::Unknown));
    assert_eq!(assistant.estimated_cost_usd(), None);
    assert_eq!(loaded.active_path_unknown_costs(), 1);
    assert_eq!(loaded.active_path_cost_usd(), 0.0);

    // No ledger row is created by promotion alone.
    assert_eq!(h.requested_monthly().await.total_requests, 0);
    h.finish().await;
}

#[tokio::test]
async fn arena_column_with_provider_cost_preserves_billed_cost_when_promoted() {
    let mut h = spawn(400.0, 8).await;
    let usage = shale_core::TokenUsage {
        input_tokens: 120,
        output_tokens: 60,
        provider_cost_usd: Some(0.00042),
        ..Default::default()
    };
    let latency = shale_core::ResponseLatency::from_metrics(150, 900, 60);
    let conv_id = shale_core::ConversationId::new();
    h.handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: Some(conv_id),
            prompt: "Explain Pin".into(),
            response: "Pin prevents moves.".into(),
            reasoning: None,
            response_status: Some(MessageStatus::Complete),
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "openrouter/auto".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: Some(usage),
            latency: Some(latency),
            pricing: Some(shale_core::ReplyPricing::Unknown),
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let loaded = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;

    let assistant = &loaded.current_active_path()[1];
    assert_eq!(assistant.usage, Some(usage));
    assert_eq!(assistant.estimated_cost_usd(), Some(0.00042));
    assert_eq!(loaded.active_path_unknown_costs(), 0);
    assert!((loaded.active_path_cost_usd() - 0.00042).abs() < 1e-12);

    let reloaded = h.store.load_tree(conv_id).unwrap();
    let persisted = &reloaded.current_active_path()[1];
    assert_eq!(persisted.usage, Some(usage));
    assert_eq!(persisted.estimated_cost_usd(), Some(0.00042));
    assert_eq!(reloaded.active_path_unknown_costs(), 0);
    assert!((reloaded.active_path_cost_usd() - 0.00042).abs() < 1e-12);

    // No ledger row is created by promotion alone.
    assert_eq!(h.requested_monthly().await.total_requests, 0);
    h.finish().await;
}

#[tokio::test]
async fn compaction_and_titles_increase_monthly_spend() {
    let mut h = spawn(400.0, 8).await;
    let conv_id = seed_chat(&h.store);
    let mut parent = h.store.get_conversation(conv_id).unwrap().active_leaf;
    for i in 0..3 {
        let user = shale_core::Message::user(conv_id, parent, format!("Follow-up {i}"));
        h.store.insert_message(&user).unwrap();
        let reply = shale_core::Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::OpenAi,
            MODEL,
            format!("Follow-up reply {i}"),
            MessageStatus::Complete,
        );
        h.store.insert_message(&reply).unwrap();
        parent = Some(reply.id);
    }
    h.store.set_active_leaf(conv_id, parent).unwrap();
    let baseline = h.requested_monthly().await;

    h.handle
        .send(AppCommand::RegenerateTitle {
            conversation_id: conv_id,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            local_only: false,
        })
        .unwrap();
    let titled = h.monthly_with_requests(2).await;
    assert!(titled.total_cost_usd > baseline.total_cost_usd);

    h.handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let compacted = h.monthly_with_requests(3).await;
    assert!(compacted.total_cost_usd > titled.total_cost_usd);

    // The incrementally updated figure matches the persisted ledger.
    let from_db = h.requested_monthly().await;
    assert_eq!(from_db.total_requests, 3);
    assert_eq!(from_db.total_usage, compacted.total_usage);
    assert!((from_db.total_cost_usd - compacted.total_cost_usd).abs() < 1e-9);
    h.finish().await;
}

#[tokio::test]
async fn deleting_a_conversation_mid_stream_still_counts_the_partial_reply() {
    let mut h = spawn(40.0, 400).await;
    let conv_id = shale_core::ConversationId::new();
    h.handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write a long treatise on B-trees and their variants".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamDelta { text_delta, .. } if !text_delta.trim().is_empty() => Some(()),
        _ => None,
    })
    .await;
    h.handle
        .send(AppCommand::DeleteConversation {
            conversation_id: conv_id,
        })
        .unwrap();
    let monthly = h.monthly_with_requests(1).await;
    assert!(monthly.total_usage.output_tokens > 0);
    h.finish().await;
}

/// Runs a turn whose first round calls a tool (10 input and 4 output tokens)
/// and whose second round gets the given failing response.
async fn assert_first_round_is_counted_when_round_2_fails(
    status: &'static str,
    body: &'static str,
) {
    let (base_url, mock_task) =
        spawn_tool_call_mock_server_with_round_2(1, Some((status, body))).await;
    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("ledger-mcp", &tmp.path().join("never-crash")),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. }
            if tools
                .iter()
                .filter(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID)
                .count()
                == 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Call the echo tool".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let (message_id, tool_call_id) = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            message_id,
            tool_call,
            ..
        } => Some((message_id, tool_call.id)),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id,
            tool_call_id,
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamError { .. } => Some(()),
        CoreEvent::StreamFinished { .. } => panic!("round 2 must fail"),
        _ => None,
    })
    .await;

    // The live figure is updated, and the ledger and the message agree with it.
    let monthly = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            monthly_summary: Some(monthly),
            ..
        } if monthly.total_requests == 1 => Some(monthly),
        _ => None,
    })
    .await;
    let first_round = shale_core::TokenUsage {
        input_tokens: 10,
        output_tokens: 4,
        ..Default::default()
    };
    assert_eq!(monthly.total_usage, first_round);
    let recorded = store.compute_cost_summary().unwrap();
    assert_eq!(recorded.total_requests, 1);
    assert_eq!(recorded.total_usage, first_round);
    let message = store.get_message(message_id).unwrap();
    assert!(matches!(message.status, MessageStatus::Error(_)));
    assert_eq!(message.usage, Some(first_round));

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn finished_tool_rounds_are_counted_when_the_next_request_is_rejected() {
    assert_first_round_is_counted_when_round_2_fails(
        "400 Bad Request",
        r#"{"error":{"message":"rejected"}}"#,
    )
    .await;
}

#[tokio::test]
async fn finished_tool_rounds_are_counted_when_the_next_stream_breaks() {
    assert_first_round_is_counted_when_round_2_fails(
        "200 OK",
        "data: {\"error\":{\"message\":\"upstream failed\"}}\n\n",
    )
    .await;
}

/// Waits for the next cost summary with `requests` entries and the daily usage sent with it.
async fn summary_with_days(
    h: &mut Harness,
    requests: u64,
) -> (shale_core::CostSummary, UsageByDay) {
    let summary = recv_until(&mut h.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } if summary.total_requests == requests => {
            Some(summary)
        }
        _ => None,
    })
    .await;
    let usage = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UsageByDayUpdated { usage, .. } => Some(usage),
        _ => None,
    })
    .await;
    (summary, usage)
}

fn assert_days_match((summary, usage): &(shale_core::CostSummary, UsageByDay)) {
    let mut total = UsageTotals::default();
    for entry in usage.entries() {
        total.add(&entry.totals);
    }
    assert_eq!(total.request_count, summary.total_requests);
    assert_eq!(total.usage, summary.total_usage);
    assert!((total.cost_usd - summary.total_cost_usd).abs() < 1e-9);
}

/// Issue #657: the days add up to the total, after a full refresh and after a live request.
#[tokio::test]
async fn daily_usage_agrees_with_the_total_and_follows_new_requests() {
    let mut h = spawn(400.0, 8).await;
    seed_chat(&h.store);
    let request = AppCommand::RequestCostSummary {
        period: CostPeriod::Last30Days,
    };
    h.handle.send(request.clone()).unwrap();
    assert_days_match(&summary_with_days(&mut h, 1).await);

    h.handle
        .send(AppCommand::RunQuickAsk {
            window_id: WindowId::new(),
            request_id: 1,
            prompt: "Explain Pin".into(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let live = summary_with_days(&mut h, 2).await;
    assert_days_match(&live);

    h.handle.send(request).unwrap();
    assert_days_match(&summary_with_days(&mut h, 2).await);
    h.finish().await;
}

#[tokio::test]
async fn usage_csv_is_private_and_never_replaces_a_file() {
    async fn export(h: &mut Harness, expected_title: &str) {
        h.handle
            .send(AppCommand::ExportUsageCsv {
                period: CostPeriod::AllTime,
            })
            .unwrap();
        recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, .. } if title == expected_title => Some(()),
            _ => None,
        })
        .await;
        // The notification is sent just before the task ends, and a second export of the
        // same period is ignored until then.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let dir = tempfile::tempdir().unwrap();
    let config = EngineConfig {
        export_dir_override: Some(dir.path().to_path_buf()),
        ..test_engine_config()
    };
    let mut h = spawn_with(config, 400.0, 8).await;
    export(&mut h, "No Usage to Export").await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    seed_chat(&h.store);
    export(&mut h, "Usage Exported").await;
    export(&mut h, "Usage Exported").await;
    let files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    for file in &files {
        let csv = std::fs::read_to_string(file).unwrap();
        let lines: Vec<_> = csv.split("\r\n").collect();
        assert_eq!(lines[0], USAGE_CSV_HEADER);
        assert!(
            lines[1].ends_with(",OpenAI,gpt-4o,1,0,1000000,0,0,0,0,2.5"),
            "{csv}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
    h.finish().await;
}

/// Review of #881: windows can wait for different periods at the same time, so no request may
/// be dropped, and the days of the month come with every total of the month.
#[tokio::test]
async fn every_requested_period_gets_its_days() {
    let mut h = spawn(400.0, 8).await;
    seed_chat(&h.store);
    let periods = [
        CostPeriod::Last7Days,
        CostPeriod::Last30Days,
        CostPeriod::AllTime,
    ];
    for period in periods {
        h.handle
            .send(AppCommand::RequestCostSummary { period })
            .unwrap();
    }
    for expected in periods {
        for part in [expected, CostPeriod::ThisMonth] {
            recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
                CoreEvent::UsageByDayUpdated { period, .. } if period == part => Some(()),
                _ => None,
            })
            .await;
        }
    }
    h.finish().await;
}

/// Review of #881: a failed query was only logged, so the page waited for its chart forever.
#[tokio::test]
async fn failed_usage_query_is_reported_and_a_retry_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usage.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&path, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let rename = |from: &str, to: &str| {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    };
    let period = CostPeriod::Last7Days;
    rename("usage_ledger", "hidden_ledger");
    handle
        .send(AppCommand::RequestCostSummary { period })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::UsageByDayFailed { period: failed } if failed == period => Some(()),
        _ => None,
    })
    .await;

    rename("hidden_ledger", "usage_ledger");
    handle
        .send(AppCommand::RequestCostSummary { period })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::UsageByDayUpdated { period: ready, .. } if ready == period => Some(()),
        _ => None,
    })
    .await;
    handle.shutdown();
}
