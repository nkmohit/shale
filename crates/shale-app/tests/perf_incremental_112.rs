//! End-to-end engine regression tests for issue #112:
//! Single-conversation mutations (create, send, stream complete, rename, pin,
//! cancel, delete) emit incremental `CoreEvent::ConversationSummaryUpdated` /
//! `CoreEvent::ConversationDeleted` instead of resending the entire sidebar via
//! `CoreEvent::ConversationsLoaded`, and maintain `CostSummaryUpdated`
//! incrementally in memory matching SQLite ground truth.

use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_bench::mock_server::{MockServerConfig, spawn_mock_server};
use shale_core::{
    AppCommand, CoreEvent, CostPeriod, MessageStatus, ModelParams, ProviderConfig, ProviderKind,
    SecretKey,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;

async fn recv_until<F, T>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 3,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

async fn wait_bootstrap(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

#[tokio::test]
async fn single_conversation_turns_and_mutations_emit_incremental_sidebar_and_cost_updates() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(400.0, 5, 16))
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

    // Configure OpenAI pointing at local mock server.
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = mock.base_url_v1();
    cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: ProviderKind::OpenAi.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-112"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAi) => Some(()),
        _ => None,
    })
    .await;

    // 1. CreateConversation -> emits ConversationSummaryUpdated, NOT ConversationsLoaded.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Incremental Perf Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let created_summary = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { .. } => {
            panic!("CreateConversation must not resend full ConversationsLoaded");
        }
        CoreEvent::ConversationSummaryUpdated { summary } => Some(summary),
        _ => None,
    })
    .await;
    let conv_id = created_summary.id;
    assert_eq!(created_summary.title, "Incremental Perf Chat");
    assert_eq!(created_summary.message_count, 0);

    // 2. SendMessage & complete turn -> emits incremental CostSummaryUpdated and
    //    ConversationSummaryUpdated with updated message_count & preview, ZERO ConversationsLoaded.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Explain incremental updates.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let mut finished = false;
    let mut post_turn_summary = None;
    let mut incremental_cost = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(finished && post_turn_summary.is_some() && incremental_cost.is_some()) {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ConversationsLoaded { .. } => {
                    panic!("SendMessage/StreamFinished must not resend full ConversationsLoaded");
                }
                CoreEvent::StreamFinished {
                    conversation_id,
                    status,
                    ..
                } if conversation_id == conv_id => {
                    assert_eq!(status, MessageStatus::Complete);
                    finished = true;
                }
                CoreEvent::ConversationSummaryUpdated { summary }
                    if summary.id == conv_id && summary.message_count == 2 =>
                {
                    post_turn_summary = Some(summary);
                }
                CoreEvent::CostSummaryUpdated { summary, .. } if summary.total_requests == 1 => {
                    incremental_cost = Some(summary);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for incremental turn summary and cost");

    let post_turn_summary = post_turn_summary.expect("post-turn summary");
    assert_eq!(post_turn_summary.message_count, 2);
    assert!(
        post_turn_summary
            .preview
            .as_deref()
            .is_some_and(|p| !p.is_empty()),
        "expected non-empty preview after completed turn"
    );
    let incremental_cost = incremental_cost.expect("incremental cost");
    assert_eq!(incremental_cost.total_requests, 1);
    assert!(incremental_cost.total_cost_usd > 0.0);

    // Explicit RequestCostSummary from SQLite must match the incremental cache identically.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last30Days,
        })
        .unwrap();
    let db_cost = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::Last30Days,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(incremental_cost.total_requests, db_cost.total_requests);
    assert_eq!(incremental_cost.total_usage, db_cost.total_usage);
    assert!((incremental_cost.total_cost_usd - db_cost.total_cost_usd).abs() < 1e-9);

    // 3. Rename & Pin -> incremental ConversationSummaryUpdated, ZERO ConversationsLoaded.
    handle
        .send(AppCommand::RenameConversation {
            conversation_id: conv_id,
            title: "Renamed Perf Chat".into(),
        })
        .unwrap();
    let renamed = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { .. } => {
            panic!("RenameConversation must not resend full ConversationsLoaded");
        }
        CoreEvent::ConversationSummaryUpdated { summary }
            if summary.id == conv_id && summary.title == "Renamed Perf Chat" =>
        {
            Some(summary)
        }
        _ => None,
    })
    .await;
    assert_eq!(renamed.message_count, 2);

    handle
        .send(AppCommand::PinConversation {
            conversation_id: conv_id,
            pinned: true,
        })
        .unwrap();
    let pinned = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { .. } => {
            panic!("PinConversation must not resend full ConversationsLoaded");
        }
        CoreEvent::ConversationSummaryUpdated { summary }
            if summary.id == conv_id && summary.pinned =>
        {
            Some(summary)
        }
        _ => None,
    })
    .await;
    assert!(pinned.pinned);

    // The delete confirmation can ask for the branch count of a stored conversation.
    handle
        .send(AppCommand::CountConversationBranches {
            conversation_id: conv_id,
        })
        .unwrap();
    let branch_count = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationBranchesCounted {
            conversation_id,
            branch_count,
        } if conversation_id == conv_id => Some(branch_count),
        _ => None,
    })
    .await;
    assert_eq!(branch_count, 1);

    // 4. DeleteConversation -> emits ConversationDeleted + incremental CostSummaryUpdated (back to 0),
    //    ZERO ConversationsLoaded.
    handle
        .send(AppCommand::DeleteConversation {
            conversation_id: conv_id,
        })
        .unwrap();
    let mut got_deleted = false;
    let mut after_delete_cost = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(got_deleted && after_delete_cost.is_some()) {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ConversationsLoaded { .. } => {
                    panic!("DeleteConversation must not resend full ConversationsLoaded");
                }
                CoreEvent::ConversationDeleted { conversation_id }
                    if conversation_id == conv_id =>
                {
                    got_deleted = true;
                }
                CoreEvent::CostSummaryUpdated { summary, .. } => {
                    after_delete_cost = Some(summary);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for delete and incremental cost decrement");

    let after_delete_cost = after_delete_cost.expect("cost summary after delete");
    assert_eq!(after_delete_cost.total_requests, 0);
    assert!((after_delete_cost.total_cost_usd - 0.0).abs() < 1e-12);

    handle.shutdown();
    mock.shutdown().await;
}
