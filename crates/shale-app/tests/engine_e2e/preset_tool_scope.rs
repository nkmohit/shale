//! Issue #587: a preset's bound MCP servers limit the tools of a request.

use super::helpers::*;
use super::*;

use shale_app::EngineHandle;
use shale_core::{AssistantPreset, ConversationId, PresetId, ToolCallRecord, builtin_presets};

type Events = mpsc::UnboundedReceiver<CoreEvent>;

fn start_engine() -> (EngineHandle, Events, Arc<Store>) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    (handle, rx, store)
}

fn preset_bound_to(servers: &[&str]) -> AssistantPreset {
    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "Scoped".into();
    preset.hotkey_slot = None;
    preset.enabled_mcp_servers = servers.iter().map(|id| (*id).to_owned()).collect();
    preset
}

async fn connect_server(
    handle: &EngineHandle,
    rx: &mut Events,
    config: shale_core::McpServerConfig,
) -> Vec<shale_core::McpToolSpec> {
    let id = config.id.clone();
    handle.send(AppCommand::SaveMcpServer { config }).unwrap();
    recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. } => {
            let own: Vec<_> = tools.into_iter().filter(|t| t.server_id == id).collect();
            (!own.is_empty()).then_some(own)
        }
        _ => None,
    })
    .await
}

fn send_message(handle: &EngineHandle, preset_id: PresetId) -> ConversationId {
    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Use every tool.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: Some(preset_id),
        })
        .unwrap();
    conversation_id
}

/// Waits for the turn to finish and returns the tool calls it stored.
async fn finished_tool_calls(
    rx: &mut Events,
    store: &Store,
    conversation_id: ConversationId,
) -> Vec<ToolCallRecord> {
    let message_id = recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            message_id,
            ..
        } if id == conversation_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("turn failed: {error}"),
        _ => None,
    })
    .await;
    store.get_message(message_id).unwrap().tool_calls
}

fn called_servers(calls: &[ToolCallRecord]) -> Vec<&str> {
    let mut servers: Vec<&str> = calls.iter().map(|c| c.server_id.as_str()).collect();
    servers.sort_unstable();
    servers.dedup();
    servers
}

/// The mock model calls every tool it is offered, so the stored calls show the offered tools.
#[tokio::test]
async fn requests_offer_only_the_tools_of_servers_bound_to_the_active_preset() {
    let tmp = tempfile::tempdir().unwrap();
    let never_crash = tmp.path().join("never");
    let (base_url, mock) = spawn_tool_call_mock_server(4).await;
    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    for server_id in ["files", "fetch"] {
        let tools = connect_server(
            &handle,
            &mut rx,
            mock_stdio_mcp_config(server_id, &never_crash),
        )
        .await;
        // The grants show that "Always allow" does not widen a preset.
        for tool in tools {
            handle
                .send(AppCommand::SetToolAlwaysAllow {
                    server_id: server_id.into(),
                    shown_definition: Some(tool.approval_binding()),
                    tool_name: tool.name,
                    allowed: true,
                })
                .unwrap();
        }
    }
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } => {
            (preferences.always_allow_tools.len() == 4).then_some(())
        }
        _ => None,
    })
    .await;

    // Each preset is selected right before the message, without waiting in between.
    for (bound, expected) in [
        (vec!["fetch"], vec!["fetch"]),
        (vec![], vec!["fetch", "files"]),
        (vec!["deleted-server"], vec!["unknown"]),
    ] {
        let preset = preset_bound_to(&bound);
        let preset_id = preset.id;
        handle.send(AppCommand::SavePreset { preset }).unwrap();
        handle.send(AppCommand::SelectPreset { preset_id }).unwrap();
        let conversation_id = send_message(&handle, preset_id);
        let calls = finished_tool_calls(&mut rx, &store, conversation_id).await;
        assert_eq!(
            called_servers(&calls),
            expected,
            "preset bound to {bound:?}"
        );
    }

    // A Quick Ask prompt that continues as a chat is limited in the same way.
    let preset = preset_bound_to(&["files"]);
    let preset_id = preset.id;
    handle.send(AppCommand::SavePreset { preset }).unwrap();
    handle.send(AppCommand::SelectPreset { preset_id }).unwrap();
    let promoted_id = ConversationId::new();
    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: shale_core::WindowId::new(),
            conversation_id: Some(promoted_id),
            prompt: "Use every tool.".into(),
            response: String::new(),
            response_status: None,
            unsent_draft: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            usage: None,
            latency: None,
            preset_id: Some(preset_id),
        })
        .unwrap();
    let calls = finished_tool_calls(&mut rx, &store, promoted_id).await;
    assert_eq!(called_servers(&calls), ["files"]);

    // Another window chooses a preset without a limit. This window still shows its own.
    let unlimited = preset_bound_to(&[]);
    let chosen_elsewhere = unlimited.id;
    handle
        .send(AppCommand::SavePreset { preset: unlimited })
        .unwrap();
    handle
        .send(AppCommand::SelectPreset {
            preset_id: chosen_elsewhere,
        })
        .unwrap();
    let conversation_id = send_message(&handle, preset_id);
    let calls = finished_tool_calls(&mut rx, &store, conversation_id).await;
    assert_eq!(called_servers(&calls), ["files"]);

    handle.shutdown();
    mock.abort();
}

#[tokio::test]
async fn unbinding_a_server_while_its_call_waits_for_approval_stops_the_call() {
    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("calls.json");
    let (base_url, mock) = spawn_tool_call_mock_server(1).await;
    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    connect_server(
        &handle,
        &mut rx,
        logging_stdio_mcp_config("files", &call_log),
    )
    .await;

    let mut preset = preset_bound_to(&["files"]);
    let preset_id = preset.id;
    handle
        .send(AppCommand::SavePreset {
            preset: preset.clone(),
        })
        .unwrap();
    handle.send(AppCommand::SelectPreset { preset_id }).unwrap();
    let conversation_id = send_message(&handle, preset_id);
    let (message_id, tool_call_id) = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            message_id,
            tool_call,
            ..
        } => Some((message_id, tool_call.id)),
        _ => None,
    })
    .await;

    preset.enabled_mcp_servers = vec!["fetch".into()];
    handle.send(AppCommand::SavePreset { preset }).unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PresetsUpdated { presets, .. } => presets
            .iter()
            .any(|p| p.id == preset_id && p.enabled_mcp_servers == ["fetch"])
            .then_some(()),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id,
        })
        .unwrap();

    let calls = finished_tool_calls(&mut rx, &store, conversation_id).await;
    assert_eq!(calls.len(), 1);
    assert!(
        matches!(&calls[0].approval, ToolApprovalState::Denied { reason } if reason.contains("not bound")),
        "unexpected decision: {:?}",
        calls[0].approval
    );
    assert!(!call_log.exists(), "the server must not receive tools/call");

    handle.shutdown();
    mock.abort();
}
