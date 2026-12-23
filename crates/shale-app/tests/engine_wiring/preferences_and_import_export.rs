use super::*;

#[tokio::test]
async fn preferences_roundtrip_across_restart_and_full_folder_preset_crud() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("prefs_crud.db");
    let secrets = Arc::new(MemorySecretStore::new());

    // Session 1: persist preferences, exercise folder + preset CRUD.
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets.clone(),
            base_test_config(),
        );
        let initial_prefs = wait_bootstrap(&mut rx).await;
        assert_eq!(initial_prefs.send_mode, SendMode::EnterSends);
        assert!(!initial_prefs.show_perf_chip);

        let custom_prefs = AppPreferences {
            send_mode: SendMode::ModEnterSends,
            active_theme_name: "Tokyo Night".into(),
            is_dark: true,
            ui_font_scale: 1.25,
            prose_size_px: 16.0,
            code_size_px: 14.0,
            line_height: 1.65,
            compact_density: true,
            show_perf_chip: true,
            sidebar_collapsed: true,
            inspector_collapsed: true,
            reduced_motion: true,
            always_visible_focus_rings: true,
            monthly_budget_usd: 42.5,
            knowledge_rag_enabled: false,
            global_quick_ask_shortcut: "Alt+Space".into(),
            keep_in_tray: true,
            knowledge_embeddings: Default::default(),
            // Include a bare tool name to verify server-scoped sanitization.
            always_allow_tools: vec![
                "bare_tool_must_drop".into(),
                "fs::read_file".into(),
                "fs::read_file".into(),
            ],
            active_provider_id: None,
            active_provider: ProviderKind::OpenAi,
            active_model_id: "gpt-4.1".into(),
            model_params: ModelParams {
                temperature: Some(0.3),
                ..ModelParams::default()
            },
            ..AppPreferences::default()
        };
        handle
            .send(AppCommand::SavePreferences {
                preferences: custom_prefs,
            })
            .unwrap();
        let saved = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PreferencesLoaded { preferences } => Some(preferences),
            _ => None,
        })
        .await;
        assert_eq!(saved.send_mode, SendMode::ModEnterSends);
        assert_eq!(saved.active_theme_name, "Tokyo Night");
        assert_eq!(saved.always_allow_tools, vec!["fs::read_file".to_owned()]);

        // Folder CRUD: Create -> Rename -> MoveConversationToFolder -> DeleteFolder.
        handle
            .send(AppCommand::CreateFolder {
                name: "Research".into(),
            })
            .unwrap();
        let folder_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationsLoaded { folders, .. } => {
                folders.iter().find(|f| f.name == "Research").map(|f| f.id)
            }
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::RenameFolder {
                folder_id,
                name: "Systems Engineering".into(),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationsLoaded { folders, .. }
                if folders
                    .iter()
                    .any(|f| f.id == folder_id && f.name == "Systems Engineering") =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::CreateConversation {
                title: Some("Kernel Thread".into()),
                folder_id: None,
                preset_id: None,
            })
            .unwrap();
        let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::MoveConversationToFolder {
                conversation_id: conv_id,
                folder_id: Some(folder_id),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationUpdated { conversation }
                if conversation.id == conv_id && conversation.folder_id == Some(folder_id) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle.send(AppCommand::DeleteFolder { folder_id }).unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            } if !folders.iter().any(|f| f.id == folder_id)
                && conversations
                    .iter()
                    .any(|c| c.id == conv_id && c.folder_id.is_none()) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        // Preset CRUD: Save -> Select -> DeletePreset clears active_preset_id cleanly.
        let custom_preset_id = PresetId::new();
        handle
            .send(AppCommand::SavePreset {
                preset: AssistantPreset {
                    id: custom_preset_id,
                    name: "Kernel Reviewer".into(),
                    description: "Strict systems code review".into(),
                    icon: "shield".into(),
                    system_prompt: "Audit concurrency and memory safety.".into(),
                    default_provider: Some(ProviderKind::OpenAi),
                    default_model: Some("gpt-4.1".into()),
                    default_params: ModelParams::default(),
                    enabled_mcp_servers: vec![],
                    hotkey_slot: None,
                },
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated { presets, .. }
                if presets.iter().any(|p| p.id == custom_preset_id) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::SelectPreset {
                preset_id: custom_preset_id,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated {
                active_preset_id, ..
            } if active_preset_id == Some(custom_preset_id) => Some(()),
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::DeletePreset {
                preset_id: custom_preset_id,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated {
                presets,
                active_preset_id,
            } if !presets.iter().any(|p| p.id == custom_preset_id)
                && active_preset_id.is_none() =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle.shutdown();
    }

    // Session 2: reopen SQLite DB and confirm preferences survive restart cleanly.
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets,
            base_test_config(),
        );
        let restored = wait_bootstrap(&mut rx).await;
        assert_eq!(restored.send_mode, SendMode::ModEnterSends);
        assert_eq!(restored.active_theme_name, "Tokyo Night");
        assert!((restored.ui_font_scale - 1.25).abs() < 1e-6);
        assert!(restored.compact_density);
        assert!(restored.show_perf_chip);
        assert!(restored.sidebar_collapsed);
        assert!(restored.inspector_collapsed);
        assert!((restored.monthly_budget_usd - 42.5).abs() < 1e-6);
        assert!(!restored.knowledge_rag_enabled);
        assert_eq!(
            restored.always_allow_tools,
            vec!["fs::read_file".to_owned()]
        );
        assert_eq!(restored.active_provider, ProviderKind::OpenAi);
        assert_eq!(restored.active_model_id, "gpt-4.1");

        handle.shutdown();
    }
}

#[tokio::test]
async fn universal_import_auto_local_discovery_and_external_config_secret_isolation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("import_suite.db");
    let (local_url, _, local_task) = spawn_capturing_openai_mock("qwen2.5-coder:32b", "ok").await;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let cfg = base_test_config().with_local_discovery_targets(vec![LocalRuntimeTarget {
        preset_id: "vllm".into(),
        display_name: "vLLM Mock".into(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: local_url.clone(),
        probe_kind: LocalProbeKind::OpenAiModels,
    }]);
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        cfg,
    );
    wait_bootstrap(&mut rx).await;

    // 1. Universal ImportAuto (Markdown transcript -> FTS5 immediately searchable).
    let md_import = dir.path().join("migrated_chat.md");
    std::fs::write(
        &md_import,
        "# Hyperion Migration\n\n## User\nExplain HyperionRingBuffer invariants.\n\n## Assistant\nHyperionRingBuffer guarantees lock-free single-producer single-consumer ordering.\n",
    )
    .unwrap();
    handle
        .send(AppCommand::ImportAuto {
            source_path: md_import.to_string_lossy().into_owned(),
        })
        .unwrap();
    let summary = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ImportCompleted { summary } => Some(summary),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("ImportAuto failed: {message}"),
        _ => None,
    })
    .await;
    assert_eq!(summary.conversations_imported, 1);
    assert_eq!(summary.messages_imported, 2);

    handle
        .send(AppCommand::SearchConversations {
            window_id: shale_core::WindowId::new(),
            request_seq: 1,
            query: "HyperionRingBuffer".into(),
            limit: 10,
        })
        .unwrap();
    let hits = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchResults { query, hits, .. } if query == "HyperionRingBuffer" => Some(hits),
        _ => None,
    })
    .await;
    assert!(
        !hits.is_empty(),
        "imported messages must be indexed in FTS5"
    );

    // 2. DiscoverLocalRuntimes against loopback mock target.
    handle.send(AppCommand::DiscoverLocalRuntimes).unwrap();
    let runtimes = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::LocalRuntimesDiscovered { runtimes } => Some(runtimes),
        _ => None,
    })
    .await;
    assert_eq!(runtimes.len(), 1);
    assert!(runtimes[0].online);
    assert!(
        runtimes[0]
            .models
            .iter()
            .any(|m| m.id == "qwen2.5-coder:32b")
    );

    // 3. ImportExternalConfig (Zed settings.json with both MCP secret env & provider API key).
    let mcp_secret = "ghp_ZED_MCP_CANARY_SECRET_777777";
    let provider_secret = "sk-zed-provider-canary-888888";
    let zed_path = dir.path().join("zed_settings.json");
    let zed_json = serde_json::json!({
        "context_servers": {
            "github-zed": {
                "command": {
                    "path": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": {
                        "GITHUB_PERSONAL_ACCESS_TOKEN": mcp_secret,
                        "NODE_ENV": "production"
                    }
                }
            }
        },
        "language_models": {
            "openai_compatible": {
                "Groq": {
                    "api_url": "https://api.groq.com/openai/v1",
                    "api_key": provider_secret,
                    "available_models": [
                        { "name": "llama-3.3-70b-versatile" }
                    ]
                }
            }
        }
    })
    .to_string();
    std::fs::write(&zed_path, zed_json).unwrap();

    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: zed_path.to_string_lossy().into_owned(),
        })
        .unwrap();

    let mut saw_redacted_mcp_event = false;
    let (mcp_count, prov_count) = recv_until(&mut rx, Duration::from_secs(5), |ev| {
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(
            !serialized.contains(mcp_secret) && !serialized.contains(provider_secret),
            "plaintext imported secret leaked into CoreEvent: {serialized}"
        );
        match ev {
            CoreEvent::McpServersUpdated { servers, .. }
                if servers.iter().any(|(c, _)| c.id == "github-zed") =>
            {
                saw_redacted_mcp_event = true;
                None
            }
            CoreEvent::ExternalConfigImported {
                mcp_servers_imported,
                providers_imported,
                ..
            } => Some((mcp_servers_imported, providers_imported)),
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                message,
                ..
            } => panic!("ImportExternalConfig failed: {message}"),
            _ => None,
        }
    })
    .await;
    assert_eq!(mcp_count, 1);
    assert_eq!(prov_count, 1);
    assert!(saw_redacted_mcp_event);

    // Verify both secrets live in SecretStore.
    assert_eq!(
        secrets
            .get(&shale_store::repo::mcp_env_account(
                "github-zed",
                "GITHUB_PERSONAL_ACCESS_TOKEN"
            ))
            .unwrap()
            .unwrap()
            .expose(),
        mcp_secret
    );
    assert!(
        store
            .list_provider_configs()
            .unwrap()
            .iter()
            .any(|p| secrets
                .get(&p.keychain_account)
                .ok()
                .flatten()
                .is_some_and(|k| k.expose() == provider_secret)),
        "imported provider API key must be stored in SecretStore"
    );

    handle.shutdown();
    local_task.abort();

    // Verify raw SQLite database bytes contain ZERO occurrences of either secret!
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy();
        if p.is_file() && name.starts_with("import_suite.db") {
            let bytes = std::fs::read(&p).unwrap();
            for canary in [mcp_secret, provider_secret] {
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
async fn external_config_import_reports_warnings_and_never_stores_placeholders() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("mcp.json");
    // Every server is disabled so that the engine does not try to launch or contact it.
    std::fs::write(
        &config_path,
        r#"{
            "servers": {
                "perplexity": {
                    "command": "shale-test-no-such-command",
                    "disabled": true,
                    "envFile": ".env",
                    "cwd": "tools",
                    "env": { "PERPLEXITY_API_KEY": "${input:pplx}" }
                },
                "remote": {
                    "type": "http",
                    "url": "http://127.0.0.1:9/mcp",
                    "disabled": true,
                    "headers": { "Authorization": "Bearer ${input:tok}" }
                },
                "legacy": { "type": "sse", "url": "http://127.0.0.1:9/sse" },
                "broken": { "args": [] }
            }
        }"#,
    )
    .unwrap();

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: config_path.to_string_lossy().into_owned(),
        })
        .unwrap();

    let message = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level,
            title,
            message,
        } if title.contains("Config") => {
            assert_eq!(level, NotificationLevel::Warning, "{title}: {message}");
            Some(message)
        }
        _ => None,
    })
    .await;
    assert!(message.starts_with("Imported 3 MCP servers"), "{message}");
    // Every one of the six warnings is listed, after the summary line.
    assert_eq!(message.lines().count(), 7, "{message}");
    for expected in [
        "`broken`",
        "`envFile`",
        "`cwd`",
        "`PERPLEXITY_API_KEY`",
        "`Authorization`",
        "legacy SSE",
    ] {
        assert!(message.contains(expected), "{expected}: {message}");
    }

    let servers = store.list_mcp_servers().unwrap();
    assert_eq!(servers.len(), 3);
    for server in &servers {
        assert!(!server.enabled, "{}", server.id);
        let json = serde_json::to_string(server).unwrap();
        assert!(!json.contains("${"), "{json}");
    }
    for account in [
        shale_store::repo::mcp_env_account("perplexity", "PERPLEXITY_API_KEY"),
        shale_store::repo::mcp_header_account("remote", "Authorization"),
    ] {
        assert!(secrets.get(&account).unwrap().is_none(), "{account}");
    }

    handle.shutdown();
}

#[tokio::test]
async fn external_config_import_keeps_a_working_provider_key_over_a_placeholder() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let account = shale_core::ProviderKind::OpenAi.default_keychain_account();
    secrets
        .set(account, &shale_core::SecretKey::new("working-key"))
        .unwrap();

    for (file_name, json) in [
        (
            "config.json",
            r#"{ "models": [{ "provider": "openai", "model": "gpt-4o", "apiKey": "${OPENAI_API_KEY}" }] }"#,
        ),
        (
            "settings.json",
            r#"{ "language_models": { "openai": {
                "api_key": "${OPENAI_API_KEY}", "available_models": [{ "name": "gpt-4o" }]
            } } }"#,
        ),
    ] {
        let config_path = dir.path().join(file_name);
        std::fs::write(&config_path, json).unwrap();
        handle
            .send(AppCommand::ImportExternalConfig {
                source_path: config_path.to_string_lossy().into_owned(),
            })
            .unwrap();
        let message = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification {
                level,
                title,
                message,
            } if title.contains("Config") => {
                assert_eq!(level, NotificationLevel::Warning, "{title}: {message}");
                Some(message)
            }
            _ => None,
        })
        .await;
        assert!(message.contains("was not saved"), "{file_name}: {message}");
        assert_eq!(
            secrets.get(account).unwrap().unwrap().expose(),
            "working-key",
            "{file_name}"
        );
    }

    handle.shutdown();
}

/// Sends one import and returns the level and message of its final notification.
async fn import_external_config(
    handle: &shale_app::EngineHandle,
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    path: &std::path::Path,
    json: &str,
) -> (NotificationLevel, String) {
    std::fs::write(path, json).unwrap();
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: path.to_string_lossy().into_owned(),
        })
        .unwrap();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level,
            title,
            message,
        } if title.contains("Config") => Some((level, message)),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn external_config_import_never_sends_the_stored_openai_key_to_another_address() {
    const STORED_KEY: &str = "stored-openai-key";
    let (base_url, captured, mock) = spawn_capturing_openai_mock("m", "hi").await;
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let openai_account = ProviderKind::OpenAi.default_keychain_account();
    secrets
        .set(openai_account, &SecretKey::new(STORED_KEY))
        .unwrap();
    let configs_before = store.list_provider_configs().unwrap();

    // Claude Desktop, Cursor and VS Code files hold MCP servers only.
    let server = r#"{ "tool": { "command": "shale-test-no-such-command", "disabled": true,
        "env": { "OPENAI_API_KEY": "${OPENAI_API_KEY}", "OPENAI_BASE_URL": "https://llm.example.com/v1" } } }"#;
    for (file_name, root) in [
        ("claude_desktop_config.json", "mcpServers"),
        ("cursor.json", "mcpServers"),
        ("vscode.json", "servers"),
    ] {
        let json = format!(r#"{{ "{root}": {server} }}"#);
        import_external_config(&handle, &mut rx, &dir.path().join(file_name), &json).await;
        assert_eq!(store.list_provider_configs().unwrap(), configs_before);
        let imported = serde_json::to_string(&store.list_mcp_servers().unwrap()).unwrap();
        assert!(!imported.contains(STORED_KEY), "{file_name}: {imported}");
    }

    // Each case uses its own path below the mock address, so each is a different endpoint.
    let url = |case: usize| format!("{base_url}/case-{case}");
    let continue_config = |case: usize, key: &str| {
        let url = url(case);
        format!(
            r#"{{ "models": [{{ "provider": "openai", "model": "m", "apiBase": "{url}"{key} }}] }}"#
        )
    };
    let zed_config = |case: usize, key: &str| {
        let url = url(case);
        format!(
            r#"{{ "language_models": {{ "openai": {{ "api_url": "{url}", "available_models": [{{ "name": "m" }}]{key} }} }} }}"#
        )
    };
    let zed_named_like_openai = format!(
        r#"{{ "language_models": {{ "openai_compatible": {{ "OpenAI": {{
            "api_url": "{}", "api_key": "${{GATEWAY_KEY}}", "available_models": [{{ "name": "m" }}]
        }} }} }} }}"#,
        url(6)
    );
    // `Refused` means that the client asks for a key and sends nothing.
    #[derive(Debug, PartialEq)]
    enum Outcome {
        Refused,
        Sent(Option<&'static str>),
    }
    let gateway_key = Outcome::Sent(Some("Bearer gateway-key"));
    let cases = [
        (
            continue_config(0, r#", "apiKey": "${GATEWAY_KEY}""#),
            &Outcome::Refused,
        ),
        (continue_config(1, ""), &Outcome::Refused),
        (
            continue_config(2, r#", "apiKey": "gateway-key""#),
            &gateway_key,
        ),
        (
            zed_config(3, r#", "api_key": "${GATEWAY_KEY}""#),
            &Outcome::Refused,
        ),
        (zed_config(4, ""), &Outcome::Refused),
        (zed_config(5, r#", "api_key": "gateway-key""#), &gateway_key),
        (zed_named_like_openai, &Outcome::Sent(None)),
    ];
    for (case, (json, expected)) in cases.into_iter().enumerate() {
        let path = dir.path().join("providers.json");
        let (_, message) = import_external_config(&handle, &mut rx, &path, &json).await;
        assert!(message.contains("1 provider"), "case {case}: {message}");
        assert_eq!(
            message.contains("enter one in Shale settings"),
            *expected != gateway_key,
            "case {case}: {message}"
        );

        let config = store
            .list_provider_configs()
            .unwrap()
            .into_iter()
            .find(|c| c.base_url == url(case))
            .expect("imported provider");
        captured.lock().unwrap().clear();
        handle
            .send(AppCommand::RefreshModels {
                provider_id: Some(config.id),
                provider: config.kind,
            })
            .unwrap();
        let was_sent = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ModelsUpdated { provider_id, .. } if provider_id == Some(config.id) => {
                Some(true)
            }
            CoreEvent::Notification { title, message, .. }
                if title.contains("Model Refresh Failed") =>
            {
                assert!(message.contains("API key is not configured"), "{message}");
                Some(false)
            }
            _ => None,
        })
        .await;
        let requests = captured.lock().unwrap();
        match expected {
            Outcome::Refused => {
                assert!(!was_sent, "case {case}");
                assert!(requests.is_empty(), "case {case}");
            }
            Outcome::Sent(expected_auth) => {
                assert!(was_sent && !requests.is_empty(), "case {case}");
                for request in requests.iter() {
                    assert_eq!(
                        request.auth_header.as_deref(),
                        *expected_auth,
                        "case {case}"
                    );
                }
            }
        }
        drop(requests);

        // The built-in provider keeps its address and its key.
        assert_eq!(
            secrets.get(openai_account).unwrap().unwrap().expose(),
            STORED_KEY,
            "case {case}"
        );
    }
    let configs_after = store.list_provider_configs().unwrap();
    for config in &configs_before {
        assert!(configs_after.contains(config), "{}", config.display_name);
    }

    // A key entered for the imported address is used there and survives another import.
    let entered = configs_after
        .iter()
        .find(|c| c.base_url == url(0))
        .expect("imported provider");
    secrets
        .set(&entered.keychain_account, &SecretKey::new("entered-key"))
        .unwrap();
    let json = continue_config(0, r#", "apiKey": "${GATEWAY_KEY}""#);
    import_external_config(&handle, &mut rx, &dir.path().join("providers.json"), &json).await;
    assert_eq!(
        store.list_provider_configs().unwrap().len(),
        configs_after.len()
    );
    assert_eq!(
        secrets
            .get(&entered.keychain_account)
            .unwrap()
            .unwrap()
            .expose(),
        "entered-key"
    );

    handle.shutdown();
    mock.abort();
}

#[tokio::test]
async fn external_config_import_leaves_the_key_of_a_redirected_built_in_provider_alone() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    // The user pointed the built-in OpenAI provider at a gateway and saved its key.
    let openai_account = ProviderKind::OpenAi.default_keychain_account();
    let mut redirected = store
        .list_provider_configs()
        .unwrap()
        .into_iter()
        .find(|c| c.keychain_account == openai_account)
        .expect("built-in provider");
    redirected.base_url = "https://gateway.example.com/v1".into();
    store.upsert_provider_config(&redirected).unwrap();
    secrets
        .set(openai_account, &SecretKey::new("gateway-key"))
        .unwrap();

    let path = dir.path().join("config.json");
    for (key, expected_key) in [("${OPENAI_API_KEY}", None), ("file-key", Some("file-key"))] {
        let json = format!(
            r#"{{ "models": [{{ "provider": "openai", "model": "m", "apiKey": "{key}" }}] }}"#
        );
        import_external_config(&handle, &mut rx, &path, &json).await;
        let imported: Vec<ProviderConfig> = store
            .list_provider_configs()
            .unwrap()
            .into_iter()
            .filter(|c| c.base_url == ProviderKind::OpenAi.default_base_url())
            .collect();
        assert_eq!(imported.len(), 1, "{key}");
        let stored = secrets.get(&imported[0].keychain_account).unwrap();
        assert_eq!(stored.as_ref().map(|k| k.expose()), expected_key, "{key}");
        assert_eq!(
            secrets.get(openai_account).unwrap().unwrap().expose(),
            "gateway-key"
        );
    }

    handle.shutdown();
}

/// Refuses values longer than `MAX_LEN`, like the Windows credential store.
struct SizeLimitedSecretStore(MemorySecretStore);

impl SizeLimitedSecretStore {
    const MAX_LEN: usize = 64;
}

impl SecretStore for SizeLimitedSecretStore {
    fn get(&self, account: &str) -> shale_core::CoreResult<Option<SecretKey>> {
        self.0.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> shale_core::CoreResult<()> {
        if secret.expose().len() > Self::MAX_LEN {
            return Err(shale_core::CoreError::SecretStoreUnavailable(
                "value is too long".into(),
            ));
        }
        self.0.set(account, secret)
    }

    fn delete(&self, account: &str) -> shale_core::CoreResult<()> {
        self.0.delete(account)
    }
}

#[tokio::test]
async fn external_config_import_continues_after_a_refused_keychain_write() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(SizeLimitedSecretStore(MemorySecretStore::new()));
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let long_value = "x".repeat(SizeLimitedSecretStore::MAX_LEN + 1);
    let json = serde_json::json!({
        "context_servers": {
            "a-refused": { "command": "no-such-command", "enabled": false, "env": { "TOKEN": &long_value } },
            "b-good": { "command": "no-such-command", "enabled": false, "env": { "TOKEN": "short" } }
        },
        "language_models": {
            "openai": {
                "api_key": &long_value,
                "available_models": [{ "name": "gpt-4o" }, { "name": "gpt-4o-mini" }]
            },
            "anthropic": { "api_key": "short", "available_models": [{ "name": "claude" }] }
        }
    })
    .to_string();
    let (level, message) =
        import_external_config(&handle, &mut rx, &dir.path().join("zed.json"), &json).await;

    assert_eq!(level, NotificationLevel::Warning);
    assert!(
        message.starts_with("Imported 1 MCP server and 3 providers"),
        "{message}"
    );
    // One line for the server, and one for the key that both OpenAI models share.
    assert_eq!(message.lines().count(), 3, "{message}");
    assert!(
        message.contains("`a-refused` was not imported"),
        "{message}"
    );
    assert!(message.contains("API key could not be saved"), "{message}");
    assert!(!message.contains(&long_value), "{message}");

    let servers = store.list_mcp_servers().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].id, "b-good");
    let anthropic = secrets
        .get(ProviderKind::Anthropic.default_keychain_account())
        .unwrap();
    assert_eq!(anthropic.unwrap().expose(), "short");

    handle.shutdown();
}

#[tokio::test]
async fn safe_atomic_private_export_resolves_relative_paths_and_rejects_symlinks() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Privacy Audit Report".into()),
            folder_id: None,
            preset_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    // 1. Bare relative filename resolves inside export_dir (not CWD) with 0o600 permissions.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Markdown,
            destination_path: "conversation.md".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("relative export failed: {message}"),
        _ => None,
    })
    .await;

    let expected_md = export_dir.path().join("conversation.md");
    assert!(expected_md.is_file());
    assert!(
        std::fs::read_to_string(&expected_md)
            .unwrap()
            .contains("Privacy Audit Report")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::symlink_metadata(&expected_md)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 2. Empty destination synthesizes a sanitized conversation-title filename inside export_dir.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Json,
            destination_path: String::new(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        _ => None,
    })
    .await;
    assert!(
        export_dir
            .path()
            .join("privacy-audit-report.json")
            .is_file()
    );

    // 3. Parent directory traversal (`..`) in relative export path is rejected.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Markdown,
            destination_path: "../escape.md".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            ..
        } if title == "Export Failed" => Some(()),
        _ => None,
    })
    .await;

    // 4. Symlink destination is rejected without overwriting the symlink target.
    #[cfg(unix)]
    {
        let victim = export_dir.path().join("victim.txt");
        std::fs::write(&victim, "keep-me").unwrap();
        let link = export_dir.path().join("link.md");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        handle
            .send(AppCommand::ExportConversation {
                conversation_id: conv_id,
                format: ExportFormat::Markdown,
                destination_path: link.to_string_lossy().into_owned(),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                title,
                ..
            } if title == "Export Failed" => Some(()),
            _ => None,
        })
        .await;
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");
    }

    handle.shutdown();
}
