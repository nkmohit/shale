use super::*;

#[tokio::test]
async fn mcp_secret_isolation_redacted_events_toggle_and_scoped_always_allow_e2e() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mcp_sec.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // 1. Save an HTTP MCP server with secret query token and Authorization header (disabled).
    let query_canary = "canary_http_query_tok_5454";
    let header_canary = "Bearer canary_http_hdr_5454";
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), header_canary.into());
    handle
        .send(AppCommand::SaveMcpServer {
            config: McpServerConfig {
                id: "remote-api".into(),
                name: "Remote API".into(),
                transport: McpTransport::Http {
                    url: format!("https://mcp.example.com/v1?token={query_canary}"),
                    headers,
                },
                enabled: false,
                tool_timeout_secs: None,
            },
        })
        .unwrap();

    let ui_cfg = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let json = serde_json::to_string(&ev).unwrap();
        assert!(
            !json.contains(query_canary) && !json.contains(header_canary),
            "MCP secret leaked into CoreEvent: {json}"
        );
        match ev {
            CoreEvent::McpServersUpdated { servers, .. } => servers
                .into_iter()
                .find(|(c, _)| c.id == "remote-api")
                .map(|(c, _)| c),
            _ => None,
        }
    })
    .await;

    // Confirm UI received redacted URL and empty header value.
    match &ui_cfg.transport {
        McpTransport::Http { url, headers } => {
            assert_eq!(url, "https://mcp.example.com/v1?[REDACTED]");
            assert_eq!(headers.get("Authorization").map(String::as_str), Some(""));
        }
        other => panic!("expected HTTP transport, got {other:?}"),
    }

    // Round-trip the redacted UI config through SaveMcpServer and toggle via SetMcpServerEnabled:
    // stored credentials must survive untouched!
    let mut renamed = ui_cfg.clone();
    renamed.name = "Remote API Renamed".into();
    handle
        .send(AppCommand::SaveMcpServer { config: renamed })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, .. }
            if servers
                .iter()
                .any(|(c, _)| c.id == "remote-api" && c.name == "Remote API Renamed") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SetMcpServerEnabled {
            server_id: "remote-api".into(),
            enabled: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, .. }
            if servers
                .iter()
                .any(|(c, _)| c.id == "remote-api" && !c.enabled) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let rehydrated = store.get_mcp_server("remote-api").unwrap();
    assert_eq!(
        rehydrated.transport,
        McpTransport::Http {
            url: format!("https://mcp.example.com/v1?token={query_canary}"),
            headers: BTreeMap::from([("Authorization".into(), header_canary.into())]),
        }
    );

    // 2. Connect TWO stdio MCP servers (`srv_a` and `srv_b`) both exposing `echo_tool`.
    handle
        .send(AppCommand::SaveMcpServer {
            config: simple_stdio_mcp_config("srv_a"),
        })
        .unwrap();
    handle
        .send(AppCommand::SaveMcpServer {
            config: simple_stdio_mcp_config("srv_b"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(c, s)| {
                c.id == "srv_a" && matches!(s, McpServerStatus::Connected { .. })
            }) && servers.iter().any(|(c, s)| {
                c.id == "srv_b" && matches!(s, McpServerStatus::Connected { .. })
            }) && tools.len() >= 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Grant Always allow STRICTLY to `srv_a::echo_tool`.
    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: "srv_a".into(),
            tool_name: "echo_tool".into(),
            allowed: true,
        })
        .unwrap();
    let prefs = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences
                .always_allow_tools
                .iter()
                .any(|k| k == "srv_a::echo_tool") =>
        {
            Some(preferences)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        prefs.always_allow_tools,
        vec!["srv_a::echo_tool".to_owned()]
    );

    // Configure provider A targeting `srv_a`'s echo_tool -> must auto-execute with ZERO ToolApprovalRequested!
    let (mock_a_url, mock_a_task) = spawn_targeted_tool_mock_server("srv_a").await;
    let prov_a_id = ProviderId::new();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: prov_a_id,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Tool Mock A".into(),
                base_url: mock_a_url,
                enabled: true,
                keychain_account: "provider:tool-mock-a".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == prov_a_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_a = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a,
            parent_id: None,
            content: "Invoke srv_a echo".into(),
            attachments: vec![],
            provider_id: Some(prov_a_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id, ..
        } if conversation_id == conv_a => {
            panic!("srv_a::echo_tool should have auto-approved without prompting")
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_a => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error on conv_a: {error}"),
        _ => None,
    })
    .await;

    // Now target `srv_b`'s echo_tool -> MUST STILL require explicit approval!
    let (mock_b_url, mock_b_task) = spawn_targeted_tool_mock_server("srv_b").await;
    let prov_b_id = ProviderId::new();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: prov_b_id,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Tool Mock B".into(),
                base_url: mock_b_url,
                enabled: true,
                keychain_account: "provider:tool-mock-b".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == prov_b_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_b = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_b,
            parent_id: None,
            content: "Invoke srv_b echo".into(),
            attachments: vec![],
            provider_id: Some(prov_b_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let (msg_b_id, tc_b_id) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } if conversation_id == conv_b => {
            assert_eq!(tool_call.server_id, "srv_b");
            assert_eq!(tool_call.tool_name, "echo_tool");
            Some((message_id, tool_call.id))
        }
        CoreEvent::StreamFinished {
            conversation_id, ..
        } if conversation_id == conv_b => {
            panic!("srv_b::echo_tool MUST NOT auto-approve from srv_a::echo_tool grant!")
        }
        _ => None,
    })
    .await;

    // Explicitly approve srv_b's call and confirm clean completion.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_b,
            message_id: msg_b_id,
            tool_call_id: tc_b_id,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_b => Some(()),
        _ => None,
    })
    .await;

    // 3. Reconfiguring srv_a via SaveMcpServer revokes its Always allow grant.
    let mut reconfigured_a = simple_stdio_mcp_config("srv_a");
    reconfigured_a.name = "Mock srv_a v2".into();
    handle
        .send(AppCommand::SaveMcpServer {
            config: reconfigured_a,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if !preferences
                .always_allow_tools
                .iter()
                .any(|k| k.starts_with("srv_a::")) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
    mock_a_task.abort();
    mock_b_task.abort();

    // Verify raw SQLite bytes contain ZERO occurrences of HTTP query/header secret canaries.
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy();
        if p.is_file() && name.starts_with("mcp_sec.db") {
            let bytes = std::fs::read(&p).unwrap();
            for canary in [query_canary, header_canary] {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "secret canary `{canary}` leaked into SQLite file {}",
                    p.display()
                );
            }
        }
    }
}

#[tokio::test]
async fn legacy_and_imported_argument_credentials_are_moved_out_of_sqlite() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mcp_args.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());

    // A row written before arguments were protected. The in-memory store is
    // volatile, so startup must leave it alone and say so.
    let legacy_arg = "--api-key=fake-legacy-key";
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "INSERT INTO mcp_servers (id, name, transport_json, enabled, sort_order)
             VALUES ('legacy', 'Legacy', ?1, 0, 0)",
            [format!(
                r#"{{"type":"stdio","command":"srv","args":["{legacy_arg}"]}}"#
            )],
        )
        .unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, message, .. }
            if title == "MCP Credentials Not Protected" =>
        {
            assert!(message.contains("legacy"));
            Some(())
        }
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_mcp_server("legacy").unwrap().transport,
        McpTransport::Stdio {
            command: "srv".into(),
            args: vec![legacy_arg.into()],
            env: BTreeMap::new(),
        }
    );

    let config_path = dir.path().join("claude_desktop_config.json");
    let dsn = "postgresql://admin:fake-dsn-pw@db/prod";
    let config = serde_json::json!({
        "mcpServers": {"postgres": {"command": "npx", "args": [dsn], "disabled": true}}
    });
    std::fs::write(&config_path, config.to_string()).unwrap();
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: config_path.to_string_lossy().into_owned(),
        })
        .unwrap();
    let mut warned = false;
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        let json = serde_json::to_string(&ev).unwrap();
        assert!(!json.contains("fake-"), "credential in CoreEvent: {json}");
        match ev {
            CoreEvent::Notification { title, .. } if title == "MCP Credential in Arguments" => {
                warned = true;
                None
            }
            CoreEvent::ExternalConfigImported { .. } => Some(()),
            _ => None,
        }
    })
    .await;
    assert!(warned, "importing an argument credential must warn");
    assert_eq!(
        secrets
            .get(&shale_store::repo::mcp_arg_account("postgres", 0))
            .unwrap()
            .unwrap()
            .expose(),
        dsn
    );
    let stored: String = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row(
            "SELECT transport_json FROM mcp_servers WHERE id = 'postgres'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!stored.contains("fake-dsn-pw"), "{stored}");
    handle.shutdown();
}
