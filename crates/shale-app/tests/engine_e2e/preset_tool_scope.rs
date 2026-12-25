//! Issue #587: a preset's bound MCP servers limit the tools of a request.

use super::helpers::*;
use super::*;

use shale_app::EngineHandle;
use shale_core::{
    ActivePreset, AssistantPreset, ConversationId, PresetId, ToolCallRecord, builtin_presets,
};

type Events = shale_app::CoreEventReceiver;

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
    send_message_with(handle, ActivePreset::Id(preset_id))
}

fn send_message_with(handle: &EngineHandle, preset_id: ActivePreset) -> ConversationId {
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
            preset_id,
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
            model_chosen: false,
            pricing: None,
            provider_id: None,
            window_id: shale_core::WindowId::new(),
            conversation_id: Some(promoted_id),
            prompt: "Use every tool.".into(),
            response: String::new(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            usage: None,
            latency: None,
            preset_id: ActivePreset::Id(preset_id),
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
            always_allow: false,
            shown_definition: None,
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

/// A stored preset that cannot be read must not lift the limit of the active one.
#[tokio::test]
async fn unreadable_presets_do_not_lift_the_limit_of_the_active_one() {
    let tmp = tempfile::tempdir().unwrap();
    let never_crash = tmp.path().join("never");
    let db_path = tmp.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let active = preset_bound_to(&["fetch"]);
    let broken = preset_bound_to(&[]);
    for preset in [&active, &broken] {
        store.upsert_preset(preset).unwrap();
    }
    store
        .set_setting("ui.active_preset_id", &active.id.to_string())
        .unwrap();
    let make_unreadable = |id: PresetId| {
        let database = rusqlite::Connection::open(&db_path).unwrap();
        let changed = database
            .execute(
                "UPDATE presets SET data_json = '{}' WHERE id = ?1",
                [id.to_string()],
            )
            .unwrap();
        assert_eq!(changed, 1);
    };
    make_unreadable(broken.id);

    let (base_url, mock) = spawn_tool_call_mock_server(4).await;
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    for server_id in ["files", "fetch"] {
        let config = mock_stdio_mcp_config(server_id, &never_crash);
        for tool in connect_server(&handle, &mut rx, config).await {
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

    // The window has not been told its presets, so it cannot name one.
    let conversation_id = send_message_with(&handle, ActivePreset::Unknown);
    let calls = finished_tool_calls(&mut rx, &store, conversation_id).await;
    assert_eq!(called_servers(&calls), ["fetch"]);

    // A second window opens. The first must not hear that its preset is gone.
    handle.send(AppCommand::SyncWindowState).unwrap();
    let mut told_failure = false;
    let mut synced = false;
    recv_until(&mut rx, Duration::from_secs(10), |ev| {
        match ev {
            CoreEvent::PresetsUpdated { presets, .. } => {
                panic!("sent {} presets after a failed read", presets.len())
            }
            CoreEvent::Notification { title, .. } => {
                told_failure |= title == "Could Not Read Your Data"
            }
            CoreEvent::ConversationsLoaded { .. } => synced = true,
            _ => {}
        }
        (told_failure && synced).then_some(())
    })
    .await;

    // The active preset itself cannot be read, so no tool is offered.
    make_unreadable(active.id);
    let conversation_id = send_message_with(&handle, ActivePreset::Unknown);
    let calls = finished_tool_calls(&mut rx, &store, conversation_id).await;
    assert_eq!(called_servers(&calls), ["unknown"]);

    handle.shutdown();
    mock.abort();
}

/// A chat keeps the prompt of a deleted preset, and so it keeps the limit on servers too.
#[tokio::test]
async fn deleting_a_preset_keeps_its_limit_for_the_chats_that_use_it() {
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
    let preset = preset_bound_to(&["fetch"]);
    let preset_id = preset.id;
    store.upsert_preset(&preset).unwrap();
    let mut conversation = shale_core::Conversation::new("Limited");
    conversation.preset_id = Some(preset_id);
    let conversation_id = conversation.id;
    store.create_conversation(&conversation).unwrap();

    let open = AppCommand::SelectConversation { conversation_id };
    async fn opened(rx: &mut Events) -> shale_core::ConversationTree {
        recv_until(rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ConversationLoaded { tree } => Some(*tree),
            _ => None,
        })
        .await
    }
    // The engine holds the chat in memory when the preset is deleted.
    handle.send(open.clone()).unwrap();
    opened(&mut rx).await;
    handle.send(AppCommand::DeletePreset { preset_id }).unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PresetsUpdated { presets, .. } => {
            presets.iter().all(|p| p.id != preset_id).then_some(())
        }
        _ => None,
    })
    .await;

    for _ in 0..2 {
        handle.send(open.clone()).unwrap();
        let tree = opened(&mut rx).await;
        // A window sends the preset that the chat names.
        let named = tree.conversation().preset_id;
        let preset_id = named.map_or(ActivePreset::None, ActivePreset::Id);
        let first_message = tree.current_active_path().first().map(|m| m.id);
        let command = match first_message {
            None => AppCommand::SendMessage {
                conversation_id,
                parent_id: None,
                content: "Use every tool.".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4.1".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id,
            },
            // An edit, because the mock calls no tools once the history has results of tools.
            Some(target_message_id) => AppCommand::EditAndBranch {
                conversation_id,
                target_message_id,
                new_content: "Use every tool again.".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4.1".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id,
            },
        };
        handle.send(command).unwrap();
        let calls = finished_tool_calls(&mut rx, &store, conversation_id).await;
        assert_eq!(called_servers(&calls), ["fetch"]);
    }
    handle.shutdown();
    mock.abort();
}
