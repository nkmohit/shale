//! Issue #465: monthly spend covers every billed request and survives deletion.

use super::helpers::*;
use super::*;

const MODEL: &str = "gpt-4o";

struct Harness {
    handle: shale_app::EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
    store: Arc<Store>,
    mock: shale_bench::MockServerHandle,
}

async fn spawn(tokens_per_sec: f64, tokens: usize) -> Harness {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(tokens_per_sec, 5, tokens))
        .await
        .expect("spawn mock server");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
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
            window_id: shale_core::WindowId::new(),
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
            window_id: shale_core::WindowId::new(),
            conversation_id: None,
            prompt: "Explain Pin".into(),
            response: "Pin prevents moves.".into(),
            response_status: None,
            unsent_draft: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
            usage: Some(usage),
            latency: None,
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
async fn compaction_and_titles_increase_monthly_spend() {
    let mut h = spawn(400.0, 8).await;
    let conv_id = seed_chat(&h.store);
    let baseline = h.requested_monthly().await;

    h.handle
        .send(AppCommand::RegenerateTitle {
            conversation_id: conv_id,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: MODEL.into(),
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
        CoreEvent::McpServersUpdated { tools, .. } if tools.len() == 2 => Some(()),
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
