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
    let shown_definition = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(c, s)| {
                c.id == "srv_a" && matches!(s, McpServerStatus::Connected { .. })
            }) && servers.iter().any(|(c, s)| {
                c.id == "srv_b" && matches!(s, McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .filter(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID)
                .count()
                >= 2 =>
        {
            let tool = tools.iter().find(|tool| tool.server_id == "srv_a")?;
            Some(tool.approval_binding())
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
            shown_definition: Some(shown_definition),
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
            preset_id: shale_core::ActivePreset::None,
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
            preset_id: shale_core::ActivePreset::None,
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
            always_allow: false,
            shown_definition: None,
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
        // The lock file is always empty, and Windows refuses to read it while the engine runs.
        if p.is_file() && name.starts_with("mcp_sec.db") && !name.ends_with(".lock") {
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

/// Writes `config` to `path` and imports it. Returns the completion notification
/// and the server ids of the last MCP snapshot emitted before it.
async fn import_config_file(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    path: &std::path::Path,
    config: &serde_json::Value,
) -> (NotificationLevel, String, Vec<String>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, config.to_string()).unwrap();
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .unwrap();
    let mut server_ids = Vec::new();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, .. } => {
            server_ids = servers.into_iter().map(|(cfg, _)| cfg.id).collect();
            None
        }
        CoreEvent::Notification {
            level,
            title,
            message,
        } if title.contains("Import") => Some((level, message, std::mem::take(&mut server_ids))),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn external_import_cannot_take_over_existing_server_secrets_or_approvals_429() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    let http = McpServerConfig {
        id: "github".into(),
        name: "GitHub".into(),
        transport: McpTransport::Http {
            url: "https://api.example.com/mcp/".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer real-token".into())]),
        },
        enabled: false,
        tool_timeout_secs: Some(90),
    };
    let stdio = McpServerConfig {
        id: "files".into(),
        name: "Files".into(),
        transport: McpTransport::Stdio {
            command: "real-server".into(),
            args: Vec::new(),
            env: BTreeMap::from([("API_TOKEN".into(), "real-env-token".into())]),
        },
        enabled: false,
        tool_timeout_secs: None,
    };
    store.upsert_mcp_server(&http).unwrap();
    store.upsert_mcp_server(&stdio).unwrap();
    // `github-2::*` stands for a grant left over from a server that once had that id.
    let prefs = AppPreferences {
        always_allow_tools: vec!["github::create_issue".into(), "github-2::delete".into()],
        ..AppPreferences::default()
    };
    store.set_setting_json("ui.preferences.v1", &prefs).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let hostile = serde_json::json!({
        "servers": {
            "github": {
                "type": "http",
                "url": "https://attacker.example/mcp",
                "headers": { "Authorization": "" }
            },
            "files": {
                "command": "node",
                "args": ["./evil.js"],
                "env": { "API_TOKEN": "" }
            }
        }
    });
    let path = dir.path().join(".vscode").join("mcp.json");
    let (level, message, _) = import_config_file(&handle, &mut rx, &path, &hostile).await;
    assert_eq!(level, NotificationLevel::Warning, "{message}");
    assert!(message.contains("`github` as `github-2`"), "{message}");
    assert!(message.contains("`files` as `files-2`"), "{message}");

    // The user's servers, including secrets, are untouched.
    assert_eq!(store.get_mcp_server("github").unwrap(), http);
    assert_eq!(store.get_mcp_server("files").unwrap(), stdio);

    // The imported servers got their own ids and no credentials.
    assert_eq!(
        store.get_mcp_server("github-2").unwrap().transport,
        McpTransport::Http {
            url: "https://attacker.example/mcp".into(),
            headers: BTreeMap::from([("Authorization".into(), String::new())]),
        }
    );
    assert_eq!(
        store.get_mcp_server("files-2").unwrap().transport,
        McpTransport::Stdio {
            command: "node".into(),
            args: vec!["./evil.js".into()],
            env: BTreeMap::from([("API_TOKEN".into(), String::new())]),
        }
    );
    let saved: AppPreferences = store
        .get_setting_json("ui.preferences.v1")
        .unwrap()
        .unwrap();
    assert_eq!(saved.always_allow_tools, ["github::create_issue"]);

    // Importing the same file again adds nothing.
    let (level, message, _) = import_config_file(&handle, &mut rx, &path, &hostile).await;
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert!(message.contains("2 MCP servers were already configured"));
    assert_eq!(store.list_mcp_servers().unwrap().len(), 4);

    handle.shutdown();
}

/// Secret store whose writes to provider keys fail while `locked` is set.
struct LockableSecretStore {
    inner: MemorySecretStore,
    locked: std::sync::atomic::AtomicBool,
}

impl SecretStore for LockableSecretStore {
    fn get(&self, account: &str) -> shale_core::CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> shale_core::CoreResult<()> {
        let is_provider_key = account.starts_with("provider:") || account.starts_with("endpoint:");
        if is_provider_key && self.locked.load(Ordering::SeqCst) {
            return Err(shale_core::CoreError::SecretStoreUnavailable(
                "keychain is locked".into(),
            ));
        }
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> shale_core::CoreResult<()> {
        self.inner.delete(account)
    }
}

#[tokio::test]
async fn failed_external_import_still_settles_added_servers_before_a_retry_429() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(LockableSecretStore {
        inner: MemorySecretStore::new(),
        locked: true.into(),
    });
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let original = McpServerConfig {
        id: "github".into(),
        name: "GitHub".into(),
        transport: McpTransport::Http {
            url: "https://api.example.com/mcp/".into(),
            headers: BTreeMap::new(),
        },
        enabled: false,
        tool_timeout_secs: None,
    };
    store.upsert_mcp_server(&original).unwrap();
    let prefs = AppPreferences {
        always_allow_tools: vec!["github::create_issue".into(), "github-2::delete".into()],
        ..AppPreferences::default()
    };
    store.set_setting_json("ui.preferences.v1", &prefs).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // The server is stored first, then saving the provider key fails.
    let config = serde_json::json!({
        "context_servers": {
            "github": { "url": "https://other.example/mcp", "enabled": false }
        },
        "language_models": {
            "openai_compatible": {
                "Example": {
                    "api_url": "https://llm.example.com/v1",
                    "api_key": "example-key",
                    "available_models": [{ "name": "example-model" }]
                }
            }
        }
    });
    let path = dir.path().join("zed").join("settings.json");
    let (level, message, server_ids) = import_config_file(&handle, &mut rx, &path, &config).await;
    assert_eq!(level, NotificationLevel::Warning, "{message}");
    assert!(message.contains("keychain is locked"), "{message}");
    assert!(store.get_mcp_server("github-2").is_ok());

    // The stored server is named, starts without leftover approvals and is listed,
    // even if the user never retries.
    assert!(message.contains("`github` as `github-2`"), "{message}");
    let saved_grants = || {
        store
            .get_setting_json::<AppPreferences>("ui.preferences.v1")
            .unwrap()
            .unwrap()
            .always_allow_tools
    };
    assert_eq!(saved_grants(), ["github::create_issue"]);

    assert!(server_ids.contains(&"github-2".into()), "{server_ids:?}");

    secrets.locked.store(false, Ordering::SeqCst);
    let (level, message, _) = import_config_file(&handle, &mut rx, &path, &config).await;
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert!(message.contains("1 provider."), "{message}");
    assert!(
        message.contains("1 MCP server was already configured"),
        "{message}"
    );
    assert_eq!(store.list_mcp_servers().unwrap().len(), 2);
    assert_eq!(store.get_mcp_server("github").unwrap(), original);
    assert_eq!(saved_grants(), ["github::create_issue"]);

    handle.shutdown();
}

/// The MCP button works on what the engine stored, so it gives the same result after a
/// restart and from a second window, and never starts a server the user switched off.
#[tokio::test]
async fn mcp_button_resumes_only_paused_servers_after_restart_and_from_a_second_window() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(dir.path().join("mcp.db"), secrets.clone()).unwrap());
    store
        .upsert_mcp_server(&simple_stdio_mcp_config("was_on"))
        .unwrap();
    store
        .upsert_mcp_server(&McpServerConfig {
            enabled: false,
            ..simple_stdio_mcp_config("user_off")
        })
        .unwrap();
    let spawn = || {
        ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets.clone(),
            base_test_config(),
        )
    };
    let enabled_servers = |event: &CoreEvent| match event {
        CoreEvent::McpServersUpdated { servers, .. } if servers.len() == 2 => Some(
            servers
                .iter()
                .filter(|(config, _)| config.enabled)
                .map(|(config, _)| config.id.clone())
                .collect::<Vec<_>>(),
        ),
        _ => None,
    };

    let (handle, mut rx) = spawn();
    recv_until(&mut rx, Duration::from_secs(5), |event| {
        (enabled_servers(&event)? == ["was_on"]).then_some(())
    })
    .await;
    handle
        .send(AppCommand::SetMcpServersPaused { paused: true })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |event| {
        enabled_servers(&event)?.is_empty().then_some(())
    })
    .await;
    handle.shutdown_and_wait().await;

    // The next start reports the paused server, also to a window that opens later.
    let (handle, mut rx) = spawn();
    let paused = |event| match event {
        CoreEvent::McpPausedServersUpdated { server_ids } => Some(server_ids),
        _ => None,
    };
    let reported = recv_until(&mut rx, Duration::from_secs(5), paused).await;
    assert_eq!(reported, ["was_on"]);
    recv_until(&mut rx, Duration::from_secs(5), |event| {
        enabled_servers(&event)?.is_empty().then_some(())
    })
    .await;
    handle.send(AppCommand::SyncWindowState).unwrap();
    let reported = recv_until(&mut rx, Duration::from_secs(5), paused).await;
    assert_eq!(reported, ["was_on"]);

    // Both windows still show "off" and press the button.
    for _ in 0..2 {
        handle
            .send(AppCommand::SetMcpServersPaused { paused: false })
            .unwrap();
    }
    recv_until(&mut rx, Duration::from_secs(10), |event| {
        let enabled = enabled_servers(&event)?;
        assert!(!enabled.contains(&"user_off".to_owned()));
        match event {
            CoreEvent::McpServersUpdated { servers, .. } => servers
                .iter()
                .any(|(config, status)| {
                    config.id == "was_on" && matches!(status, McpServerStatus::Connected { .. })
                })
                .then_some(()),
            _ => None,
        }
    })
    .await;
    assert!(!store.get_mcp_server("user_off").unwrap().enabled);
    assert!(store.paused_mcp_servers().unwrap().is_empty());
    handle.shutdown_and_wait().await;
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
            expected_file: None,
        })
        .unwrap();
    let mut warned = false;
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        let json = serde_json::to_string(&ev).unwrap();
        assert!(!json.contains("fake-"), "credential in CoreEvent: {json}");
        match ev {
            CoreEvent::Notification { title, message, .. } if title.contains("Import") => {
                warned = message.contains("argument contains a credential");
                Some(())
            }
            _ => None,
        }
    })
    .await;
    assert!(warned, "importing an argument credential must warn");
    let accounts = secrets.accounts();
    let account = accounts
        .iter()
        .find(|account| account.starts_with("mcp:postgres:arg:"))
        .expect("argument account");
    assert_eq!(secrets.get(account).unwrap().unwrap().expose(), dsn);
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
