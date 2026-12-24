//! Revoking `Always allow` grants (#468).

use super::*;

use shale_app::EngineHandle;
use shale_core::{McpToolSpec, ToolCallRecord};

const TOOL_KEY: &str = "srv_a::echo_tool";

type Events = shale_app::CoreEventReceiver;

/// Waits for the preferences event whose grants equal `expected`.
async fn wait_grants(rx: &mut Events, expected: &[&str]) {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences.always_allow_tools == expected =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

fn saved_grants(store: &Store) -> Vec<String> {
    store
        .get_setting_json::<AppPreferences>("ui.preferences.v1")
        .unwrap()
        .unwrap()
        .always_allow_tools
}

/// `tools` is what the window lists: a grant is for the definition shown there.
fn set_always_allow(handle: &EngineHandle, tools: &[McpToolSpec], server_id: &str, allowed: bool) {
    let shown = tools.iter().find(|tool| tool.server_id == server_id);
    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: server_id.into(),
            tool_name: "echo_tool".into(),
            allowed,
            shown_definition: shown.filter(|_| allowed).map(McpToolSpec::approval_binding),
        })
        .unwrap();
}

/// Sends a prompt that makes the mock model call `srv_a`'s tool. Returns the
/// call as first reported, and whether the engine asked for approval.
async fn call_tool(handle: &EngineHandle, rx: &mut Events) -> (ToolCallRecord, bool) {
    let sent_to = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: sent_to,
            parent_id: None,
            content: "Invoke echo".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            tool_call,
            ..
        } if conversation_id == sent_to => Some((tool_call, true)),
        CoreEvent::ToolCallUpdated {
            conversation_id,
            tool_call,
            ..
        } if conversation_id == sent_to => Some((tool_call, false)),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await
}

async fn start_with_servers(
    server_ids: &[&str],
) -> (EngineHandle, Events, Arc<Store>, Vec<McpToolSpec>) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    for id in server_ids {
        handle
            .send(AppCommand::SaveMcpServer {
                config: simple_stdio_mcp_config(id),
            })
            .unwrap();
    }
    let tools = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. }
            if server_ids
                .iter()
                .all(|id| tools.iter().any(|tool| tool.server_id == *id)) =>
        {
            Some(tools)
        }
        _ => None,
    })
    .await;
    (handle, rx, store, tools)
}

#[tokio::test]
async fn revoked_grant_asks_again_and_is_not_restored_by_a_budget_change() {
    let (handle, mut rx, store, tools) = start_with_servers(&["srv_a"]).await;
    let (mock_url, mock_task) = spawn_targeted_tool_mock_server("srv_a").await;
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: ProviderId::new(),
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Tool Mock".into(),
                base_url: mock_url,
                enabled: true,
                keychain_account: "provider:tool-mock".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ProvidersUpdated { .. }).then_some(())
    })
    .await;

    set_always_allow(&handle, &tools, "srv_a", true);
    wait_grants(&mut rx, &[TOOL_KEY]).await;

    let (call, asked) = call_tool(&handle, &mut rx).await;
    assert!(!asked, "a granted tool must not ask");
    assert!(call.auto_approved, "the record must say why it did not ask");

    set_always_allow(&handle, &tools, "srv_a", false);
    wait_grants(&mut rx, &[]).await;
    assert!(saved_grants(&store).is_empty());

    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 12.5,
            warning_pct: None,
            confirm_over_budget: None,
        })
        .unwrap();
    let after_budget_change = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } => Some(preferences),
        _ => None,
    })
    .await;
    assert!(after_budget_change.always_allow_tools.is_empty());

    let (call, asked) = call_tool(&handle, &mut rx).await;
    assert!(asked, "a revoked tool must ask again");
    assert_eq!(call.approval, shale_core::ToolApprovalState::Pending);
    assert!(!call.auto_approved);

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn revoking_all_grants_of_a_disabled_server_keeps_the_server_and_other_grants() {
    let (handle, mut rx, store, tools) = start_with_servers(&["srv_a", "srv_b"]).await;
    set_always_allow(&handle, &tools, "srv_a", true);
    wait_grants(&mut rx, &[TOOL_KEY]).await;
    set_always_allow(&handle, &tools, "srv_b", true);
    wait_grants(&mut rx, &[TOOL_KEY, "srv_b::echo_tool"]).await;

    handle
        .send(AppCommand::SetMcpServerEnabled {
            server_id: "srv_a".into(),
            enabled: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. }
            if !tools.iter().any(|tool| tool.server_id == "srv_a") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RevokeServerAlwaysAllow {
            server_id: "srv_a".into(),
        })
        .unwrap();
    wait_grants(&mut rx, &["srv_b::echo_tool"]).await;
    assert_eq!(saved_grants(&store), ["srv_b::echo_tool"]);
    assert!(store.get_mcp_server("srv_a").is_ok());

    handle.shutdown();
}
