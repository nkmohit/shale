//! Stale preferences must not change tool permissions (#570), and a request must not
//! reach a provider of another kind than the one it names (#571).

use super::*;

#[tokio::test]
async fn budget_change_keeps_a_new_always_allow_grant() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(dir.path().join("grant.db"), secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: simple_stdio_mcp_config("srv"),
        })
        .unwrap();
    let definition = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools } => servers
            .iter()
            .any(|(c, s)| c.id == "srv" && matches!(s, McpServerStatus::Connected { .. }))
            .then(|| tools.iter().find(|tool| tool.name == "echo_tool"))
            .flatten()
            .map(|tool| tool.approval_binding()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SetToolAlwaysAllow {
            shown_definition: Some(definition),
            server_id: "srv".into(),
            tool_name: "echo_tool".into(),
            allowed: true,
        })
        .unwrap();
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 42.0,
            warning_pct: None,
            confirm_over_budget: None,
        })
        .unwrap();
    let shown = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } if preferences.monthly_budget_usd == 42.0 => {
            Some(preferences)
        }
        _ => None,
    })
    .await;
    assert_eq!(shown.always_allow_tools, ["srv::echo_tool"]);
    let stored: AppPreferences = store
        .get_setting_json("ui.preferences.v1")
        .unwrap()
        .expect("stored preferences");
    assert_eq!(stored.always_allow_tools, ["srv::echo_tool"]);
    handle.shutdown();
}

#[tokio::test]
async fn message_for_a_local_model_is_never_sent_to_a_hosted_instance() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(dir.path().join("route.db"), secrets.clone()).unwrap());
    let (hosted_url, captured, hosted_task) = spawn_capturing_openai_mock("m", "leaked").await;
    let hosted = ProviderConfig {
        base_url: hosted_url,
        ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    };
    store.upsert_provider_config(&hosted).unwrap();
    // Every Ollama provider is remote, so nothing local may stand in either.
    for mut config in store.list_provider_configs().unwrap() {
        if config.kind == ProviderKind::Ollama {
            config.base_url = "https://ollama.invalid".into();
            store.upsert_provider_config(&config).unwrap();
        }
    }
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let conversation = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::None,
            conversation_id: conversation,
            parent_id: None,
            content: "private canary".into(),
            attachments: vec![],
            provider_id: Some(hosted.id),
            provider: ProviderKind::Ollama,
            model_id: "llama3.3:70b".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SendRejected { conversation_id } => {
            (conversation_id == conversation).then_some(())
        }
        CoreEvent::StreamFinished { .. } => panic!("the message must not be answered"),
        _ => None,
    })
    .await;
    let leaked = captured
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.body.contains("private canary"));
    assert!(!leaked, "the prompt reached the hosted instance");

    handle.shutdown();
    hosted_task.abort();
}
