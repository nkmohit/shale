use super::helpers::*;
use super::*;

#[tokio::test]
async fn stop_generation_on_conversation_a_leaves_conversation_b_pending_mcp_approval_untouched() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("no_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    // Connect our mock stdio MCP server.
    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-fs", &crash_flag),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_a = shale_core::ConversationId::new();
    let conv_b = shale_core::ConversationId::new();

    for (cid, prompt) in [(conv_a, "Run tool for A"), (conv_b, "Run tool for B")] {
        handle
            .send(AppCommand::SendMessage {
                conversation_id: cid,
                parent_id: None,
                content: prompt.into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4.1".into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
    }

    // Wait until BOTH conversations have pending MCP tool approval requests.
    let mut approval_a = None;
    let mut approval_b = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while approval_a.is_none() || approval_b.is_none() {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                } => {
                    if conversation_id == conv_a {
                        approval_a = Some((message_id, tool_call.id));
                    } else if conversation_id == conv_b {
                        approval_b = Some((message_id, tool_call.id));
                    }
                }
                CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for both ToolApprovalRequested events");

    let (msg_a, _tc_a) = approval_a.unwrap();
    let (msg_b, tc_b) = approval_b.unwrap();

    // Stop generation in Conversation A ONLY.
    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_a,
            message_id: Some(msg_a),
        })
        .unwrap();

    // Conversation A must finish as Cancelled, while Conversation B must NOT be cancelled or denied.
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status,
            ..
        } if conversation_id == conv_a => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        CoreEvent::StreamFinished {
            conversation_id, ..
        } if conversation_id == conv_b => {
            panic!("Conversation B must not be stopped when Conversation A stops");
        }
        CoreEvent::ToolCallUpdated {
            conversation_id,
            tool_call,
            ..
        } if conversation_id == conv_b
            && matches!(
                tool_call.approval,
                shale_core::ToolApprovalState::Denied { .. }
            ) =>
        {
            panic!("Conversation B's pending MCP approval was wrongly denied!");
        }
        _ => None,
    })
    .await;

    assert_eq!(
        store.get_message(msg_a).unwrap().status,
        MessageStatus::Cancelled
    );

    // Approve Conversation B's still-pending tool call and verify it executes and finishes cleanly.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_b,
            message_id: msg_b,
            tool_call_id: tc_b,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_b && message_id == msg_b => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error on B: {error}"),
        _ => None,
    })
    .await;

    let persisted_b = store.get_message(msg_b).unwrap();
    assert_eq!(persisted_b.status, MessageStatus::Complete);
    assert!(persisted_b.content.contains("Tool round finished cleanly."));

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn cancelling_during_multi_tool_loop_halts_immediately_without_further_approvals() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(2).await;
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("no_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-multi", &crash_flag),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-multi"
                    && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .filter(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID)
                .count()
                >= 2 =>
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
            content: "Invoke two tools in one turn.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    // Wait for the FIRST tool approval request, then immediately stop generation.
    let first_msg_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(first_msg_id),
        })
        .unwrap();

    let mut extra_approval_requests = 0usize;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id, ..
        } if conversation_id == conv_id => {
            extra_approval_requests += 1;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == first_msg_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        _ => None,
    })
    .await;

    assert_eq!(
        extra_approval_requests, 0,
        "cancelled multi-tool loop must never request approval for subsequent tool calls"
    );
    assert_eq!(
        store.get_message(first_msg_id).unwrap().status,
        MessageStatus::Cancelled
    );

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn stop_during_executing_tool_call_records_cancelled_after_start_not_denied() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let started_flag = tmp.path().join("tool-started");
    let cancel_log = tmp.path().join("cancel-log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_slow_mcp_config("mock-slow", &started_flag, &cancel_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-slow" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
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
            content: "Run the slow tool.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let (msg_id, tool_call_id) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } if conversation_id == conv_id => Some((message_id, tool_call.id)),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id,
        })
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if started_flag.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("tools/call was not dispatched");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == msg_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let persisted = store.get_message(msg_id).unwrap();
    assert_eq!(persisted.status, MessageStatus::Cancelled);
    let tool_call = persisted
        .tool_calls
        .iter()
        .find(|tc| tc.id == tool_call_id)
        .expect("persisted tool call");
    assert!(
        !matches!(tool_call.approval, ToolApprovalState::Denied { .. }),
        "SQLite stored an in-flight stop as Denied: {:?}",
        tool_call.approval
    );
    assert_eq!(
        tool_call.approval,
        ToolApprovalState::Cancelled {
            reason: "user cancelled".into()
        }
    );
    let output = tool_call.output.as_ref().expect("tool output");
    assert!(output.is_error);
    assert_eq!(
        output.content,
        "cancelled after start; may have side effects"
    );

    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&cancel_log)
                && text.contains("notifications/cancelled user cancelled")
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server never observed notifications/cancelled");
    assert!(
        !observed.contains("notifications/cancelled timeout"),
        "stop sent a timeout cancellation: {observed}"
    );

    handle.shutdown();
    mock_task.abort();
}

struct ClearPause(shale_core::ConversationId);

impl Drop for ClearPause {
    fn drop(&mut self) {
        shale_app::engine::clear_pause_after_tool_persist(self.0);
    }
}

/// An auto-approved call of the slow tool that is written to the database but
/// not sent yet. The engine is held there for a short time.
struct UnsentAutoApprovedCall {
    handle: shale_app::EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
    store: Arc<Store>,
    conv_id: shale_core::ConversationId,
    msg_id: shale_core::MessageId,
    tool_call_id: shale_core::ToolCallId,
    started_flag: std::path::PathBuf,
    cancel_log: std::path::PathBuf,
    mock_task: tokio::task::JoinHandle<()>,
    pause: ClearPause,
    _tmp: tempfile::TempDir,
}

async fn unsent_auto_approved_call() -> UnsentAutoApprovedCall {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let started_flag = tmp.path().join("tool-started");
    let cancel_log = tmp.path().join("cancel-log");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_slow_mcp_config("mock-slow", &started_flag, &cancel_log),
        })
        .unwrap();
    let shown_definition = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-slow" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) =>
        {
            let tool = tools.iter().find(|tool| tool.name == "echo_tool")?;
            Some(tool.approval_binding())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: "mock-slow".into(),
            tool_name: "echo_tool".into(),
            allowed: true,
            shown_definition: Some(shown_definition),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences
                .always_allow_tools
                .iter()
                .any(|key| key == "mock-slow::echo_tool") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    let pause = ClearPause(conv_id);
    shale_app::engine::pause_after_tool_persist(conv_id);

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Run the slow tool.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let (msg_id, tool_call_id) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(tree) = store.load_tree(conv_id)
                && let Some(msg) = tree.all_messages().find(|msg| !msg.tool_calls.is_empty())
            {
                let tool_call = &msg.tool_calls[0];
                assert_eq!(
                    tool_call.approval,
                    ToolApprovalState::Approved,
                    "always-allow must approve before dispatch"
                );
                return (msg.id, tool_call.id);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("auto-approved tool call was not persisted");

    UnsentAutoApprovedCall {
        handle,
        rx,
        store,
        conv_id,
        msg_id,
        tool_call_id,
        started_flag,
        cancel_log,
        mock_task,
        pause,
        _tmp: tmp,
    }
}

#[tokio::test]
async fn stop_during_persist_of_auto_approved_tool_does_not_dispatch() {
    let UnsentAutoApprovedCall {
        handle,
        mut rx,
        store,
        conv_id,
        msg_id,
        tool_call_id,
        started_flag,
        cancel_log,
        mock_task,
        pause: _pause,
        _tmp,
    } = unsent_auto_approved_call().await;

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status,
            ..
        } if conversation_id == conv_id && message_id == msg_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("always-allow call must not ask for approval");
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let persisted = store.get_message(msg_id).unwrap();
    let tool_call = persisted
        .tool_calls
        .iter()
        .find(|tc| tc.id == tool_call_id)
        .expect("persisted tool call");
    assert_eq!(
        tool_call.approval,
        ToolApprovalState::Denied {
            reason: "generation stopped".into()
        }
    );
    let output = tool_call.output.as_ref().expect("tool output");
    assert_eq!(output.content, "Generation stopped by user.");
    assert!(
        !started_flag.exists(),
        "Stop during persist must not dispatch tools/call"
    );
    let cancel_text = std::fs::read_to_string(&cancel_log).unwrap_or_default();
    assert!(
        !cancel_text.contains("notifications/cancelled"),
        "unstarted stop contacted the server: {cancel_text}"
    );

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn withdrawing_always_allow_during_persist_asks_before_dispatch() {
    let UnsentAutoApprovedCall {
        handle,
        mut rx,
        store,
        conv_id,
        msg_id,
        tool_call_id,
        started_flag,
        mock_task,
        pause,
        _tmp,
        ..
    } = unsent_auto_approved_call().await;

    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: "mock-slow".into(),
            tool_name: "echo_tool".into(),
            allowed: false,
            shown_definition: None,
        })
        .unwrap();
    // The hold on the first write has started. Later writes need none.
    drop(pause);

    let asked = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { tool_call, .. } => Some(tool_call),
        CoreEvent::StreamFinished { .. } => panic!("the call finished without asking"),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(asked.id, tool_call_id);
    assert_eq!(asked.approval, ToolApprovalState::Pending);
    assert_eq!(
        store.get_message(msg_id).unwrap().tool_calls[0].approval,
        ToolApprovalState::Pending
    );
    assert!(
        !started_flag.exists(),
        "a call whose approval was withdrawn must not be sent"
    );

    // The user's own approval sends the same call.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: msg_id,
            tool_call_id,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !started_flag.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the approved call was not sent");

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn branch_navigation_keeps_pending_mcp_approval_on_streaming_branch() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("no_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    // A finished answer to page back to while its regenerated sibling waits for approval.
    let conv = shale_core::Conversation::new("Compare replies");
    let conv_id = conv.id;
    store.create_conversation(&conv).unwrap();
    let prompt = shale_core::Message::user(conv_id, None, "Run a tool");
    store.insert_message(&prompt).unwrap();
    let old_reply = shale_core::Message::assistant(
        conv_id,
        Some(prompt.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "Old answer",
        MessageStatus::Complete,
    );
    store.insert_message(&old_reply).unwrap();
    store.set_active_leaf(conv_id, Some(old_reply.id)).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-fs", &crash_flag),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::Regenerate {
            conversation_id: conv_id,
            assistant_message_id: old_reply.id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let (new_id, call_id) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            message_id,
            tool_call,
            ..
        } => Some((message_id, tool_call.id)),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    // Leave through the sibling arrow, return, then leave again through the branch map.
    let navigation = [
        (
            AppCommand::SwitchBranch {
                conversation_id: conv_id,
                message_id: new_id,
                delta: -1,
            },
            old_reply.id,
        ),
        (
            AppCommand::SwitchBranch {
                conversation_id: conv_id,
                message_id: old_reply.id,
                delta: 1,
            },
            new_id,
        ),
        (
            AppCommand::SelectBranchNode {
                conversation_id: conv_id,
                message_id: old_reply.id,
            },
            old_reply.id,
        ),
    ];
    for (command, expected_leaf) in navigation {
        handle.send(command).unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ConversationLoaded { tree }
                if tree.conversation().active_leaf == Some(expected_leaf) =>
            {
                let live = tree.get(new_id).expect("streaming reply in tree");
                assert_eq!(live.status, MessageStatus::Streaming);
                assert_eq!(live.tool_calls[0].approval, ToolApprovalState::Pending);
                Some(())
            }
            CoreEvent::StreamFinished { status, .. } => {
                panic!("branch navigation ended the stream: {status:?}")
            }
            _ => None,
        })
        .await;
    }

    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: new_id,
            tool_call_id: call_id,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            message_id, status, ..
        } if message_id == new_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        _ => None,
    })
    .await;
    assert!(
        store
            .get_message(new_id)
            .unwrap()
            .content
            .contains("Tool round finished cleanly.")
    );
    assert_eq!(
        store.get_conversation(conv_id).unwrap().active_leaf,
        Some(old_reply.id)
    );

    handle.shutdown();
    mock_task.abort();
}
