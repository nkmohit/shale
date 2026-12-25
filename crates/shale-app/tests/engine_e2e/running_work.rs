//! The engine reports work only while something runs, so that the app keeps the computer
//! awake no longer than needed (#671).

use shale_app::{CoreEventReceiver, EngineHandle};
use shale_bench::MockServerHandle;

use super::helpers::*;
use super::*;

async fn engine_with_provider(base_url: String) -> (EngineHandle, CoreEventReceiver) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    (handle, rx)
}

/// A server whose replies take minutes, so that nothing ends by itself.
async fn slow_server() -> MockServerHandle {
    spawn_mock_server(MockServerConfig::ephemeral(5.0, 5, 2_000))
        .await
        .expect("spawn mock server")
}

async fn wait_for_running(handle: &EngineHandle, expected: usize) {
    let mut running = handle.running_work().subscribe();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        running.wait_for(|work| work.awake_count() == expected),
    )
    .await;
    assert!(
        result.is_ok(),
        "expected {expected} running, got {}",
        handle.running_work().subscribe().borrow().awake_count()
    );
}

fn send_message(handle: &EngineHandle, conversation_id: shale_core::ConversationId) {
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Hello".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
}

#[tokio::test]
async fn replies_and_arena_runs_count_until_stopped() {
    let mock = slow_server().await;
    let (handle, mut rx) = engine_with_provider(mock.base_url_v1()).await;
    wait_for_running(&handle, 0).await;

    let conversation_id = shale_core::ConversationId::new();
    send_message(&handle, conversation_id);
    wait_for_running(&handle, 1).await;

    let targets = MOCK_ARENA_MODELS[..2]
        .iter()
        .map(|model| ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAiCompatible,
            model_id: model.0.into(),
            params: ModelParams::default(),
        })
        .collect();
    handle
        .send(AppCommand::RunArena {
            prompt: "Compare".into(),
            targets,
            window_id: shale_core::WindowId::new(),
        })
        .unwrap();
    let session_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
        _ => None,
    })
    .await;
    wait_for_running(&handle, 3).await;

    handle.send(AppCommand::StopArena { session_id }).unwrap();
    wait_for_running(&handle, 1).await;
    handle
        .send(AppCommand::StopGeneration {
            conversation_id,
            message_id: None,
        })
        .unwrap();
    wait_for_running(&handle, 0).await;

    // Quitting in the middle of a reply ends the count as well.
    send_message(&handle, conversation_id);
    wait_for_running(&handle, 1).await;
    let mut running = handle.running_work().subscribe();
    handle.shutdown_and_wait().await;
    tokio::time::timeout(
        Duration::from_secs(5),
        running.wait_for(|work| work.awake_count() == 0),
    )
    .await
    .expect("quitting ends the work")
    .ok();
    mock.shutdown().await;
}

#[tokio::test]
async fn a_failed_reply_does_not_keep_counting() {
    // Nothing listens on this port.
    let (handle, mut rx) = engine_with_provider("http://127.0.0.1:9/v1".into()).await;
    send_message(&handle, shale_core::ConversationId::new());
    recv_until(&mut rx, Duration::from_secs(30), |ev| {
        matches!(ev, CoreEvent::StreamError { .. }).then_some(())
    })
    .await;
    wait_for_running(&handle, 0).await;
    handle.shutdown_and_wait().await;
}

#[tokio::test]
async fn a_tool_waiting_for_approval_does_not_count() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let (handle, mut rx) = engine_with_provider(mock_url).await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-fs", &tmp.path().join("no_crash")),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. }
            if tools.iter().any(|tool| tool.server_id == "mock-fs") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let mut counts = handle.running_work().subscribe();
    send_message(&handle, shale_core::ConversationId::new());
    let approval = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } => Some(AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id: tool_call.id,
            always_allow: false,
            shown_definition: None,
        }),
        _ => None,
    })
    .await;
    wait_for_running(&handle, 0).await;
    counts.mark_unchanged();

    handle.send(approval).unwrap();
    counts.changed().await.unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished { status, .. } => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        _ => None,
    })
    .await;
    wait_for_running(&handle, 0).await;
    handle.shutdown_and_wait().await;
    mock_task.abort();
}
