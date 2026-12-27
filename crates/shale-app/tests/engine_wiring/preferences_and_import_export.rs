use super::*;

use shale_core::PreferenceChange;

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
            active_scanned_url: None,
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
                base: None,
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
                request_id: None,
            })
            .unwrap();
        let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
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
                    default_instance: None,
                    default_model: Some("gpt-4.1".into()),
                    default_params: ModelParams::default(),
                    enabled_mcp_servers: vec![],
                    fallback: vec![],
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
            expected_file: None,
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
            role: None,
            has_code: false,
            sort: shale_core::SearchSort::Relevance,
            group_by_conversation: false,
            offset: 0,
            archived: shale_core::SearchArchivedScope::Exclude,
            tag: None,
            folder_id: None,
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
    // A window that opens later receives the addresses too, not only the models.
    handle.send(AppCommand::SyncWindowState).unwrap();
    let resent = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::LocalRuntimesDiscovered { runtimes } => Some(runtimes),
        _ => None,
    })
    .await;
    assert_eq!(resent, runtimes);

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
            expected_file: None,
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

    // 4. ImportExternalConfig (Continue config.yaml): settings that hold an
    // unresolved secret reference stay unset, and the user is told which ones.
    let continue_path = dir.path().join("config.yaml");
    std::fs::write(
        &continue_path,
        "mcpServers:\n  - name: continue-search\n    command: npx\n    env:\n      BRAVE_API_KEY: ${{ secrets.BRAVE_API_KEY }}\n",
    )
    .unwrap();
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: continue_path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .unwrap();
    let warning = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            message,
            ..
        } => Some(message),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("Continue import failed: {message}"),
        _ => None,
    })
    .await;
    assert!(warning.contains("continue-search") && warning.contains("BRAVE_API_KEY"));
    assert!(warning.contains("1 added MCP server is turned off"));
    assert!(!store.get_mcp_server("continue-search").unwrap().enabled);
    assert!(
        secrets
            .get(&shale_store::repo::mcp_env_account(
                "continue-search",
                "BRAVE_API_KEY"
            ))
            .unwrap()
            .is_none(),
        "an unresolved reference must never reach SecretStore"
    );

    handle.shutdown();
    local_task.abort();

    // Verify raw SQLite database bytes contain ZERO occurrences of either secret!
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy();
        // The lock file is always empty, and Windows refuses to read it while the engine runs.
        if p.is_file() && name.starts_with("import_suite.db") && !name.ends_with(".lock") {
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
async fn external_config_import_skips_a_refused_url_and_names_the_server() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("mcp.json");
    // The server is disabled so that the engine does not try to launch it.
    std::fs::write(
        &config_path,
        r#"{"mcpServers": {
            "local": {"command": "shale-test-no-such-command", "disabled": true},
            "tailnet": {"url": "https://100.101.102.103/mcp"},
            "z1": {"url": "https://100.101.102.103/mcp"},
            "z2": {"url": "https://100.101.102.103/mcp"},
            "z3": {"url": "https://100.101.102.103/mcp"},
            "z4": {"url": "https://100.101.102.103/mcp"},
            "z5": {"url": "https://100.101.102.103/mcp"},
            "z6": {"url": "https://100.101.102.103/mcp"},
            "z7": {"url": "https://100.101.102.103/mcp"},
            "z8": {"url": "https://100.101.102.103/mcp"},
            "z9": {"url": "https://100.101.102.103/mcp"}
        }}"#,
    )
    .unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: config_path.to_string_lossy().into_owned(),
            expected_file: None,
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
    assert!(
        message.starts_with("Imported 1 MCP server and"),
        "{message}"
    );
    assert!(
        message.contains("\nSkipped MCP server `tailnet`:"),
        "{message}"
    );
    // A long list is cut, so that the notification fits the window.
    assert!(message.contains("`z7`"), "{message}");
    assert!(
        message.ends_with("\nand 2 more, listed in the log"),
        "{message}"
    );
    let servers = store.list_mcp_servers().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "local");
    handle.shutdown();
}

#[tokio::test]
async fn saved_artifacts_are_marked_as_downloaded_and_explain_an_added_txt() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    for (requested, saved, is_explained) in [
        ("setup.ps1", "setup.ps1.txt", true),
        // A taken name gets a number, and the numbered file is marked too.
        ("setup.ps1", "setup.ps1 (2).txt", true),
        ("Invoice.xlsm.js", "Invoice.xlsm.js.txt", true),
        ("app.js", "app.js", false),
        ("notes.v2.txt", "notes.v2.txt", false),
        ("notes", "notes.txt", false),
    ] {
        handle
            .send(AppCommand::ExportArtifact {
                filename: requested.into(),
                content: format!("content of {saved}"),
            })
            .unwrap();
        let message = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == "Artifact Saved" => {
                Some(message)
            }
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                message,
                ..
            } => panic!("saving {requested} failed: {message}"),
            _ => None,
        })
        .await;
        assert!(message.contains(saved), "{message}");
        assert_eq!(message.contains("Added .txt"), is_explained, "{message}");

        let path = export_dir.path().join(saved);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("content of {saved}")
        );
        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/usr/bin/xattr")
                .args(["-p", "com.apple.quarantine"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(output.status.success(), "{saved} has no download mark");
        }
        #[cfg(windows)]
        {
            let mut stream = path.into_os_string();
            stream.push(":Zone.Identifier");
            let mark = std::fs::read_to_string(stream).unwrap();
            assert!(mark.contains("ZoneId=3"), "{mark:?}");
        }
    }
    assert_eq!(
        std::fs::read_to_string(export_dir.path().join("setup.ps1.txt")).unwrap(),
        "content of setup.ps1.txt",
        "a later save must not replace an earlier one"
    );
}

#[tokio::test]
async fn preview_artifact_writes_csp_private_file_and_cleans_up_on_shutdown() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let opened: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&opened);
    let mut cfg = base_test_config();
    cfg.browser_opener = shale_app::BrowserOpener::new(move |target| {
        *capture.lock().unwrap() = Some(std::path::PathBuf::from(target));
        Ok(())
    });
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    let html = "<!doctype html><html><head><title>Preview Demo</title></head><body><h1>Hi</h1><script>fetch('https://evil.example')</script></body></html>";
    let revision = shale_core::ArtifactRevision {
        version: 1,
        message_id: shale_core::MessageId::new(),
        block_index: 0,
        kind: shale_core::ArtifactKind::Html,
        language: Some("html".into()),
        filename: Some("index.html".into()),
        title: "index.html".into(),
        content: html.into(),
        line_count: 1,
        byte_len: html.len(),
        closed: true,
        start: 0,
        end: html.len(),
    };
    handle
        .send(AppCommand::PreviewArtifact {
            revision: revision.clone(),
            allow_scripts: false,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Opened HTML Preview" => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("preview failed: {message}"),
        _ => None,
    })
    .await;

    let path = opened
        .lock()
        .unwrap()
        .clone()
        .expect("browser opener received preview file path");
    assert!(path.exists(), "preview file must exist before shutdown");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';\">"
    ));
    assert!(written.contains("<iframe sandbox=\"\" referrerpolicy=\"no-referrer\""));
    assert!(!written.contains("allow-scripts"));
    assert!(!written.contains("script-src"));

    // Opt-in scripts preview writes `sandbox="allow-scripts"` and `script-src 'unsafe-inline'`.
    handle
        .send(AppCommand::PreviewArtifact {
            revision,
            allow_scripts: true,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification { title, message, .. }
            if title == "Opened HTML Preview" && message.contains("scripts enabled") =>
        {
            Some(())
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("preview with scripts failed: {message}"),
        _ => None,
    })
    .await;

    let script_path = opened
        .lock()
        .unwrap()
        .clone()
        .expect("browser opener received script preview file path");
    assert!(script_path.exists());
    let script_written = std::fs::read_to_string(&script_path).unwrap();
    assert!(script_written.contains(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';\">"
    ));
    assert!(
        script_written.contains("<iframe sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\"")
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "preview file must be mode 0600");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "preview directory must be mode 0700");
    }

    let preview_dir = path.parent().unwrap().to_path_buf();
    handle.shutdown_and_wait().await;
    assert!(
        !path.exists(),
        "engine shutdown must delete temporary HTML preview file"
    );
    assert!(
        !script_path.exists(),
        "engine shutdown must delete script-enabled HTML preview file"
    );
    assert!(
        !preview_dir.exists(),
        "engine shutdown must delete temporary HTML preview directory"
    );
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
            expected_file: None,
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
                expected_file: None,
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
    rx: &mut CoreEventReceiver,
    path: &std::path::Path,
    json: &str,
) -> (NotificationLevel, String) {
    std::fs::write(path, json).unwrap();
    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: path.to_string_lossy().into_owned(),
            expected_file: None,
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

/// What happened in Shale to the entry that a file describes, before the file is imported.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Address {
    Same,
    /// The user pointed it at another address, and any stored key is for that one.
    Changed,
    /// As `Changed`, and then removed. Its key stays in the keychain.
    ChangedAndRemoved,
}

const STORED_KEY: &str = "key-stored-in-shale";
const FILE_KEY: &str = "key-from-the-file";

/// The key field of an imported entry; `None` leaves it out.
const FILE_KEYS: [Option<&str>; 3] = [Some(FILE_KEY), Some("${SOME_KEY}"), None];

#[derive(Debug, Clone, Copy)]
struct ImportCase {
    address: Address,
    has_stored_key: bool,
    file_key: Option<&'static str>,
    /// Whether the entry was imported before.
    repeated: bool,
}

impl ImportCase {
    fn all() -> Vec<Self> {
        let mut cases = Vec::new();
        for address in [Address::Same, Address::Changed, Address::ChangedAndRemoved] {
            for has_stored_key in [true, false] {
                for file_key in FILE_KEYS {
                    for repeated in [false, true] {
                        cases.push(Self {
                            address,
                            has_stored_key,
                            file_key,
                            repeated,
                        });
                    }
                }
            }
        }
        cases
    }

    /// Whether the file has a readable key.
    fn is_usable(&self) -> bool {
        self.file_key == Some(FILE_KEY)
    }
}

#[tokio::test]
async fn imported_provider_keys_stay_with_their_address_and_are_never_replaced() {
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
    let key_in = |account: &str| {
        let key = secrets.get(account).unwrap();
        key.map(|key| key.expose().to_owned())
    };
    let providers_at = |url: &str| -> Vec<ProviderConfig> {
        let configs = store.list_provider_configs().unwrap();
        configs.into_iter().filter(|c| c.base_url == url).collect()
    };

    for (app, file_name) in [("zed", "zed.json"), ("continue", "continue.json")] {
        for (index, import_case) in ImportCase::all().into_iter().enumerate() {
            let is_usable = import_case.is_usable();
            let ImportCase {
                address,
                has_stored_key,
                file_key,
                repeated,
            } = import_case;
            let case = format!("{app}: {import_case:?}");
            let url = format!("https://{app}-{index}.example.com/v1");
            let other_url = format!("https://other-{app}-{index}.example.com/v1");
            let mut entry = serde_json::json!({});
            let (url_field, key_field) = if app == "zed" {
                entry["available_models"] = serde_json::json!([{ "name": "m" }]);
                ("api_url", "api_key")
            } else {
                entry["provider"] = "openai".into();
                entry["model"] = "m".into();
                ("apiBase", "apiKey")
            };
            entry[url_field] = url.clone().into();
            if let Some(key) = file_key {
                entry[key_field] = key.into();
            }
            let json = if app == "zed" {
                serde_json::json!({ "language_models": { "openai": entry } })
            } else {
                serde_json::json!({ "models": [entry] })
            }
            .to_string();
            let path = dir.path().join(file_name);

            // The provider exists from an earlier import, or because the user made one that
            // happens to use the same key slot as the import would.
            let mut provider = if repeated {
                import_external_config(&handle, &mut rx, &path, &json).await;
                providers_at(&url).remove(0)
            } else {
                let parsed =
                    shale_providers::detect_and_import_external_config(None, &json).unwrap();
                let provider = parsed.provider_models[0].to_provider_config().unwrap();
                store.upsert_provider_config(&provider).unwrap();
                provider
            };
            if address != Address::Same {
                provider.base_url.clone_from(&other_url);
                handle
                    .send(AppCommand::SaveProviderConfig {
                        config: provider.clone(),
                    })
                    .unwrap();
                recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
                    CoreEvent::Notification { title, .. } if title == "Provider Saved" => Some(()),
                    _ => None,
                })
                .await;
            }
            let slot = provider.keychain_account.clone();
            if has_stored_key {
                secrets.set(&slot, &SecretKey::new(STORED_KEY)).unwrap();
            } else {
                secrets.delete(&slot).unwrap();
            }
            if address == Address::ChangedAndRemoved {
                assert!(store.delete_provider_config(provider.id).unwrap());
            }

            let (_, message) = import_external_config(&handle, &mut rx, &path, &json).await;

            // The file adds its key where there was none, and only for its own address.
            let file_key = is_usable.then(|| FILE_KEY.to_owned());
            let stored_key = has_stored_key.then(|| STORED_KEY.to_owned());
            let is_same = address == Address::Same;
            let expected_key = if is_same && has_stored_key {
                stored_key.clone()
            } else {
                file_key
            };
            let imported = providers_at(&url);
            assert_eq!(imported.len(), 1, "{case}");
            assert_eq!(
                key_in(&imported[0].keychain_account),
                expected_key,
                "{case}"
            );
            assert_eq!(
                message.contains("kept the API key stored in Shale"),
                is_same && has_stored_key && is_usable,
                "{case}: {message}"
            );
            match address {
                Address::Same => assert_eq!(imported[0], provider, "{case}"),
                Address::Changed => {
                    assert_eq!(providers_at(&other_url), [provider], "{case}");
                    assert_ne!(imported[0].keychain_account, slot, "{case}");
                    assert_eq!(key_in(&slot), stored_key, "{case}");
                }
                Address::ChangedAndRemoved => {
                    assert!(providers_at(&other_url).is_empty(), "{case}");
                    if has_stored_key {
                        assert_eq!(key_in(&slot), stored_key, "{case}");
                    }
                }
            }

            // Importing the file once more changes nothing.
            import_external_config(&handle, &mut rx, &path, &json).await;
            assert_eq!(providers_at(&url), imported, "{case}");
            assert_eq!(
                key_in(&imported[0].keychain_account),
                expected_key,
                "{case}"
            );
        }
    }
    handle.shutdown();
}

#[tokio::test]
async fn imported_server_keys_stay_with_their_server_and_are_never_replaced() {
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
    let providers_before = store.list_provider_configs().unwrap();
    let env_of = |server: &McpServerConfig| match &server.transport {
        McpTransport::Stdio { env, .. } => env.clone(),
        McpTransport::Http { .. } => panic!("stdio server expected"),
    };

    for (app, file_name, root) in [
        ("claude", "claude_desktop_config.json", "mcpServers"),
        ("cursor", "cursor.json", "mcpServers"),
        ("vscode", "vscode.json", "servers"),
    ] {
        for (index, import_case) in ImportCase::all().into_iter().enumerate() {
            let is_usable = import_case.is_usable();
            let ImportCase {
                address,
                has_stored_key,
                file_key,
                repeated,
            } = import_case;
            let case = format!("{app}: {import_case:?}");
            let name = format!("{app}-{index}");
            // Disabled, so that the engine does not try to launch it.
            let mut entry = serde_json::json!({
                "command": "shale-test-no-such-command", "args": ["original"], "disabled": true
            });
            if let Some(key) = file_key {
                entry["env"] = serde_json::json!({ "API_TOKEN": key });
            }
            let json = serde_json::json!({ root: { &name: entry } }).to_string();
            let path = dir.path().join(file_name);
            let servers = || -> Vec<McpServerConfig> {
                let servers = store.list_mcp_servers().unwrap();
                servers.into_iter().filter(|s| s.name == name).collect()
            };

            if repeated {
                import_external_config(&handle, &mut rx, &path, &json).await;
            }
            let args = if address == Address::Same {
                "original"
            } else {
                "changed"
            };
            let env = has_stored_key.then(|| ("API_TOKEN".to_owned(), STORED_KEY.to_owned()));
            let server = McpServerConfig {
                id: name.clone(),
                name: name.clone(),
                transport: McpTransport::Stdio {
                    command: "shale-test-no-such-command".into(),
                    args: vec![args.into()],
                    env: env.into_iter().collect(),
                },
                enabled: false,
                tool_timeout_secs: None,
            };
            store.upsert_mcp_server(&server).unwrap();
            let is_removed = address == Address::ChangedAndRemoved;
            if is_removed {
                store.delete_mcp_server(&server.id).unwrap();
            }

            import_external_config(&handle, &mut rx, &path, &json).await;

            let after = servers();
            let mut added = after.clone();
            if !is_removed {
                // The user's server is still there, with its own command and key.
                assert!(after.contains(&server), "{case}");
                added.retain(|s| s.id != server.id);
            }
            // The file describes this very server if nothing but an unset value differs.
            let is_known =
                address == Address::Same && !is_usable && (!has_stored_key || file_key.is_some());
            assert_eq!(added.len(), usize::from(!is_known), "{case}");
            for server in &added {
                let expected = is_usable.then_some(FILE_KEY);
                let env = env_of(server);
                assert_eq!(env.get("API_TOKEN").map(String::as_str), expected, "{case}");
            }

            // Importing the file once more changes nothing.
            import_external_config(&handle, &mut rx, &path, &json).await;
            assert_eq!(servers(), after, "{case}");
        }
    }
    assert_eq!(store.list_provider_configs().unwrap(), providers_before);
    handle.shutdown();
}

#[tokio::test]
async fn continue_yaml_import_keeps_keys_with_their_address_and_out_of_the_database_456() {
    const GATEWAY: &str = "https://gateway.example.com/v1";
    let config = format!(
        r#"
models:
  - {{name: Templated, provider: openai, model: m, apiKey: canary-templated, apiBase: "${{{{ secrets.GATEWAY_URL }}}}"}}
  - {{name: Gateway, provider: openai, model: m, apiKey: canary-gateway, apiBase: "{GATEWAY}"}}
  - {{name: Public, provider: openai, model: m, apiKey: canary-public}}
  - {{name: Claude, provider: anthropic, model: m, apiKey: canary-anthropic}}
  - {{name: "${{{{ inputs.TITLE }}}}", provider: mistral, model: m, apiKey: "${{{{ secrets.MISTRAL }}}}"}}
mcpServers:
  - name: remote
    url: https://mcp.example.com/mcp
    apiKey: canary-bearer
    requestOptions:
      headers: {{X-Team: canary-header, X-Token: "${{{{ secrets.TOKEN }}}}"}}
  - name: local
    command: no-such-command
    env: {{REGION: canary-env, API_TOKEN: "${{{{ secrets.TOKEN }}}}"}}
  - name: arguments
    command: no-such-command
    args: ["--token", "${{{{ secrets.TOKEN }}}}"]
"#
    );
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(dir.path().join("shale.db"), secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let key_in = |account: &str| {
        let key = secrets.get(account).unwrap();
        key.map(|key| key.expose().to_owned())
    };
    let openai_account = ProviderKind::OpenAi.default_keychain_account();
    let anthropic_account = ProviderKind::Anthropic.default_keychain_account();
    secrets
        .set(openai_account, &SecretKey::new(STORED_KEY))
        .unwrap();

    let path = dir.path().join("config.yaml");
    let mut after_first_import = None;
    for _ in 0..2 {
        let (level, message) = import_external_config(&handle, &mut rx, &path, &config).await;
        assert_eq!(level, NotificationLevel::Warning, "{message}");
        assert!(!message.contains("canary-"), "{message}");
        assert!(!message.contains("${"), "{message}");
        assert!(message.contains("`models[0]`: the base URL"), "{message}");
        assert!(message.contains("kept the API key stored"), "{message}");

        // The stored key stays, and the gateway key is only in the gateway's own slot.
        assert_eq!(key_in(openai_account).as_deref(), Some(STORED_KEY));
        assert_eq!(
            key_in(anthropic_account).as_deref(),
            Some("canary-anthropic")
        );
        let providers = store.list_provider_configs().unwrap();
        let gateways: Vec<_> = providers.iter().filter(|p| p.base_url == GATEWAY).collect();
        assert_eq!(gateways.len(), 1);
        let gateway_account = &gateways[0].keychain_account;
        assert_eq!(key_in(gateway_account).as_deref(), Some("canary-gateway"));
        for provider in &providers {
            assert_ne!(
                key_in(&provider.keychain_account).as_deref(),
                Some("canary-templated")
            );
            assert_eq!(
                provider.keychain_account == *gateway_account,
                provider.base_url == GATEWAY
            );
        }

        // Importing the file again changes nothing.
        let servers = store.list_mcp_servers().unwrap();
        assert_eq!(servers.len(), 2, "{servers:?}");
        let state = (providers, servers);
        assert_eq!(
            *after_first_import.get_or_insert_with(|| state.clone()),
            state
        );
    }

    handle.shutdown();
    drop(store);
    std::fs::remove_file(&path).unwrap();
    const RAW_NEEDLES: &[&str] = &[
        "canary-",
        STORED_KEY,
        "${{ secrets.",
        "${{ inputs.",
        "secrets.GATEWAY_URL",
        "inputs.TITLE",
        "secrets.MISTRAL",
        "secrets.TOKEN",
    ];
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        // The lock file is always empty, and Windows refuses to read it while the engine runs.
        let is_lock = path
            .extension()
            .is_some_and(|extension| extension == "lock");
        if is_lock || !path.is_file() {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        for needle in RAW_NEEDLES {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "`{needle}` found in {}",
                path.display()
            );
        }
    }
    // Check stored SQLite values directly for the short `${` sequence without
    // colliding against arbitrary binary bytes in SQLite/WAL pages.
    let db_path = dir.path().join("shale.db");
    let conn =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let table_names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in table_names {
        let quoted = table.replace('"', "\"\"");
        let sql = format!("SELECT * FROM \"{quoted}\"");
        let mut stmt = conn.prepare(&sql).unwrap();
        let column_count = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for col in 0..column_count {
                match row.get_ref(col).unwrap() {
                    rusqlite::types::ValueRef::Text(bytes) => {
                        let text = std::str::from_utf8(bytes).unwrap();
                        for needle in ["canary-", "${", STORED_KEY] {
                            assert!(
                                !text.contains(needle),
                                "`{needle}` found in table `{table}` column {col}: {text}"
                            );
                        }
                    }
                    rusqlite::types::ValueRef::Blob(bytes) => {
                        for needle in RAW_NEEDLES {
                            assert!(
                                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                                "`{needle}` found in blob of table `{table}` column {col}"
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[tokio::test]
async fn imported_continue_server_never_starts_until_the_user_enables_it_456() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // `enabled` is no Continue setting, and the file must not be able to decide this.
    let config =
        format!("mcpServers:\n  - {{name: local, url: \"http://{address}/mcp\", enabled: true}}\n");
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let connects_within = async |millis: u64| {
        tokio::time::timeout(Duration::from_millis(millis), listener.accept())
            .await
            .is_ok()
    };

    // Neither the import nor the next two launches contact the server.
    for launch in 0..3 {
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets.clone(),
            base_test_config(),
        );
        wait_bootstrap(&mut rx).await;
        if launch == 0 {
            let path = dir.path().join("config.yaml");
            let (level, message) = import_external_config(&handle, &mut rx, &path, &config).await;
            assert_eq!(level, NotificationLevel::Success, "{message}");
            assert!(message.contains("turned off"), "{message}");
        }
        assert!(!connects_within(500).await, "launch {launch}");
        if launch == 2 {
            // The same check does see a connection once the user enables the server.
            handle
                .send(AppCommand::SetMcpServerEnabled {
                    server_id: "local".into(),
                    enabled: true,
                })
                .unwrap();
            assert!(connects_within(10_000).await);
        }
        handle.shutdown();
    }
}

#[tokio::test]
async fn hostile_import_cannot_flood_the_notification_456() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let mut servers = vec![
        serde_json::json!({ "name": "good", "command": "no-such-command" }),
        serde_json::json!({ "name": "bad", "type": "t".repeat(50_000) }),
    ];
    servers.extend(vec![serde_json::json!({ "name": "bad" }); 400]);
    let config = serde_json::json!({ "mcpServers": servers }).to_string();
    let path = dir.path().join("config.yaml");
    let (_, message) = import_external_config(&handle, &mut rx, &path, &config).await;
    assert!(message.contains("and 393 more"), "{message}");
    assert_eq!(message.lines().count(), 10);
    assert!(message.len() < 20_000, "{}", message.len());
    handle.shutdown();
}

#[tokio::test]
async fn external_config_import_does_not_replace_a_key_it_cannot_see() {
    let dir = tempdir().unwrap();
    // Without the OS keychain, a key that is stored there looks absent.
    let secrets = shale_store::secrets::DeferredSecretStore::volatile("test");
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let json = r#"{ "models": [
        { "provider": "openai", "model": "m", "apiKey": "key-from-the-file" },
        { "provider": "openai", "model": "m", "apiKey": "key-from-the-file", "apiBase": "https://llm.example.com/v1" }
    ] }"#;
    let path = dir.path().join("config.json");
    let (level, message) = import_external_config(&handle, &mut rx, &path, json).await;
    assert_eq!(level, NotificationLevel::Warning, "{message}");
    assert_eq!(message.lines().count(), 2, "{message}");
    assert!(message.contains("Provider `OpenAI`"), "{message}");
    assert!(
        message.contains("cannot check whether one is stored"),
        "{message}"
    );

    let openai_account = ProviderKind::OpenAi.default_keychain_account();
    assert!(secrets.get(openai_account).unwrap().is_none());
    // The new provider has a slot that cannot hold an older key, so its key is saved.
    let imported = store
        .list_provider_configs()
        .unwrap()
        .into_iter()
        .find(|c| c.base_url == "https://llm.example.com/v1")
        .expect("imported provider");
    let key = secrets.get(&imported.keychain_account).unwrap();
    assert_eq!(key.unwrap().expose(), FILE_KEY);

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
            request_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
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
                message,
            } if title == "Export Failed" => {
                // The view no longer shows the path, so the message has to name it.
                assert!(message.contains(&*link.to_string_lossy()), "{message}");
                Some(())
            }
            _ => None,
        })
        .await;
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");

        // 5. A path confirmed in a save dialog is used unchanged. Trimming the trailing space
        // would replace a different file.
        let neighbor = export_dir.path().join("report");
        std::fs::write(&neighbor, "keep-me").unwrap();
        let confirmed = export_dir.path().join("report ");
        handle
            .send(AppCommand::ExportConversationToConfirmedPath {
                window_id: WindowId::new(),
                conversation_id: conv_id,
                format: ExportFormat::Markdown,
                destination: confirmed.clone(),
                permission: SavePermission::CreateOnly,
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
        assert_eq!(std::fs::read_to_string(&neighbor).unwrap(), "keep-me");
        let exported = std::fs::read_to_string(&confirmed).unwrap();
        assert!(exported.contains("Privacy Audit Report"));
    }

    handle.shutdown();
}

/// Issue #503: one unknown enum value must not wipe the other settings on the next toggle.
#[tokio::test]
async fn unknown_preference_value_survives_restart_and_first_ui_toggle() {
    const KEY: &str = "ui.preferences.v1";
    let raw = r#"{"monthly_budget_usd":500.0,"always_allow_tools":["s::t"],"active_provider":"some_future_provider"}"#;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    store.set_setting(KEY, raw).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    let mut prefs = wait_bootstrap(&mut rx).await;
    assert!((prefs.monthly_budget_usd - 500.0).abs() < 1e-9);
    assert_eq!(prefs.always_allow_tools, vec!["s::t".to_owned()]);
    assert_eq!(store.get_setting(KEY).unwrap().as_deref(), Some(raw));

    prefs.sidebar_collapsed = true;
    handle
        .send(AppCommand::SavePreferences {
            preferences: prefs,
            base: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } => preferences.sidebar_collapsed.then_some(()),
        _ => None,
    })
    .await;
    let saved: AppPreferences = store.get_setting_json(KEY).unwrap().unwrap();
    assert!((saved.monthly_budget_usd - 500.0).abs() < 1e-9);
    assert_eq!(saved.always_allow_tools, vec!["s::t".to_owned()]);
    assert_eq!(
        store
            .get_setting("ui.preferences.v1.unreadable")
            .unwrap()
            .as_deref(),
        Some(raw)
    );
}

/// Waits for the next success notification titled `expected` and returns its message.
async fn recv_success_message(rx: &mut CoreEventReceiver, expected: &str) -> String {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            message,
        } if title == expected => Some(message),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("export failed: {message}"),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn exports_and_artifact_saves_never_replace_unconfirmed_files_491() {
    let export_dir = tempdir().unwrap();
    let path_of = |name: &str| export_dir.path().join(name);
    let read = |name: &str| std::fs::read_to_string(path_of(name)).unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    // 1. Default names keep non-ASCII titles apart.
    let mut conversation_ids = Vec::new();
    for title in ["日本語メモ", "Привет"] {
        handle
            .send(AppCommand::CreateConversation {
                title: Some(title.into()),
                folder_id: None,
                preset_id: None,
                request_id: None,
            })
            .unwrap();
        let id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationCreated { tree, .. } if tree.conversation().title == title => {
                Some(tree.conversation().id)
            }
            _ => None,
        })
        .await;
        conversation_ids.push(id);
    }
    let export = |index: usize, destination_path: String| {
        handle
            .send(AppCommand::ExportConversation {
                conversation_id: conversation_ids[index],
                format: ExportFormat::Markdown,
                destination_path,
            })
            .unwrap();
    };
    for index in [0, 1] {
        export(index, String::new());
        recv_success_message(&mut rx, "Export Complete").await;
    }
    assert!(read("日本語メモ.md").contains("日本語メモ"));
    assert!(read("привет.md").contains("Привет"));

    // 2. A second default export gets its own file, and the message says so.
    std::fs::write(path_of("привет.md"), "edited by the user").unwrap();
    for (destination, expected) in [("", "привет (2).md"), ("привет.md", "привет (3).md")]
    {
        export(1, destination.into());
        let message = recv_success_message(&mut rx, "Export Complete").await;
        assert!(message.contains(expected), "{message}");
        assert!(message.contains("kept the existing file привет.md"));
        assert!(read(expected).contains("Привет"));
    }
    assert_eq!(read("привет.md"), "edited by the user");

    // 3. An absolute path is replaced only once the user confirmed it in a dialog.
    let absolute = path_of("привет.md");
    export(1, absolute.to_string_lossy().into_owned());
    recv_success_message(&mut rx, "Export Complete").await;
    assert_eq!(read("привет.md"), "edited by the user");
    let export_picked = |destination: &std::path::Path, permission: SavePermission| {
        handle
            .send(AppCommand::ExportConversationToConfirmedPath {
                window_id: WindowId::new(),
                conversation_id: conversation_ids[1],
                format: ExportFormat::Markdown,
                destination: destination.to_path_buf(),
                permission,
            })
            .unwrap();
    };
    // Without permission for this file, the engine asks back and writes nothing.
    let count_files = || std::fs::read_dir(export_dir.path()).unwrap().count();
    let files_before = count_files();
    export_picked(&absolute, SavePermission::CreateOnly);
    let (asked, existing) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ExportNeedsReplaceConfirmation {
            destination,
            existing,
            ..
        } => Some((destination, existing)),
        CoreEvent::Notification { message, .. } => panic!("no question: {message}"),
        _ => None,
    })
    .await;
    assert_eq!(asked, absolute);
    assert_eq!(read("привет.md"), "edited by the user");
    assert_eq!(count_files(), files_before);
    // A free name needs no question.
    export_picked(&path_of("free.md"), SavePermission::CreateOnly);
    recv_success_message(&mut rx, "Export Complete").await;
    assert!(read("free.md").contains("Привет"));
    export_picked(&absolute, SavePermission::Replace(existing));
    recv_success_message(&mut rx, "Export Complete").await;
    assert!(read("привет.md").contains("Привет"));
    assert_eq!(count_files(), files_before + 1, "no temporary file is left");

    // 4. Artifacts keep an existing file, and two saves of one name both survive.
    std::fs::write(path_of("main.py"), "my own script").unwrap();
    for content in ["print(1)", "print(2)"] {
        handle
            .send(AppCommand::ExportArtifact {
                filename: "main.py".into(),
                content: content.into(),
            })
            .unwrap();
    }
    for _ in 0..2 {
        let message = recv_success_message(&mut rx, "Artifact Saved").await;
        assert!(message.contains("kept the existing file main.py"));
    }
    assert_eq!(read("main.py"), "my own script");
    let mut saved = [read("main (2).py"), read("main (3).py")];
    saved.sort();
    assert_eq!(saved, ["print(1)", "print(2)"]);

    // 5. A title with characters that the file system rejects still exports. macOS refuses
    // both of these; other systems accept the unassigned U+0378.
    let title = "Trip\u{FFFF} plan \u{378}";
    handle
        .send(AppCommand::CreateConversation {
            title: Some(title.into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let conversation_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } if tree.conversation().title == title => {
            Some(tree.conversation().id)
        }
        _ => None,
    })
    .await;
    // The settings page sends the suggested name instead of an empty destination.
    for destination_path in ["", "trip-plan-\u{378}.md"] {
        handle
            .send(AppCommand::ExportConversation {
                conversation_id,
                format: ExportFormat::Markdown,
                destination_path: destination_path.into(),
            })
            .unwrap();
        let message = recv_success_message(&mut rx, "Export Complete").await;
        assert!(message.contains("trip-plan"), "{message}");
    }

    handle.shutdown();
}

#[tokio::test]
async fn database_backup_and_prepared_restore_from_settings_305() {
    async fn notification(rx: &mut shale_app::CoreEventReceiver, expected: &str) -> String {
        recv_until(rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == expected => Some(message),
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                message,
                ..
            } => panic!("waiting for {expected}: {message}"),
            _ => None,
        })
        .await
    }

    let dir = tempdir().unwrap();
    let export_dir = tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let chat = shale_core::Conversation::new("In the backup");
    store.create_conversation(&chat).unwrap();
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        cfg,
    );
    wait_bootstrap(&mut rx).await;

    handle.send(AppCommand::BackupDatabase).unwrap();
    let message = notification(&mut rx, "Backup Complete").await;
    assert!(message.contains("without encryption"), "{message}");
    let files: Vec<_> = std::fs::read_dir(export_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    shale_store::verify_backup_file(&files[0]).unwrap();

    let prepare = AppCommand::PrepareDatabaseRestore {
        source_path: files[0].to_string_lossy().into_owned(),
    };
    handle.send(prepare).unwrap();
    notification(&mut rx, "Backup Checked").await;
    // A window that opens now must be able to cancel the restore too.
    handle.send(AppCommand::SyncWindowState).unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, CoreEvent::DatabaseRestoreChanged { prepared: true }).then_some(())
    })
    .await;
    // The database in use is untouched and still works.
    let later = shale_core::Conversation::new("After the backup");
    store.create_conversation(&later).unwrap();
    assert_eq!(
        shale_store::finish_pending_restore(&db_path).unwrap(),
        shale_store::PendingRestore::InUse
    );

    // The task that prepared the restore may still be ending.
    tokio::time::sleep(Duration::from_millis(100)).await;
    handle.send(AppCommand::CancelDatabaseRestore).unwrap();
    notification(&mut rx, "Restore Cancelled").await;
    assert!(!shale_store::cancel_pending_restore(&db_path).unwrap());
    assert!(store.conversation_exists(later.id).unwrap());
}

#[tokio::test]
async fn database_maintenance_commands_compact_legacy_db_and_gc_orphan_blobs_982() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy_engine.db");
    // Create a legacy DB without incremental auto_vacuum before opening Store.
    rusqlite::Connection::open(&db_path)
        .and_then(|conn| conn.execute_batch("CREATE TABLE legacy_marker (id INTEGER);"))
        .unwrap();

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let chat = shale_core::Conversation::new("Attachments");
    store.create_conversation(&chat).unwrap();
    let mut msg = shale_core::Message::user(chat.id, None, "keep me");
    msg.attachments.push(shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "live.png".into(),
        mime_type: "image/png".into(),
        kind: shale_core::AttachmentKind::Image,
        size_bytes: 9,
        path: None,
        data_base64: Some(shale_core::encode_base64(b"KEEP-LIVE")),
        blob_sha256: None,
    });
    store.insert_message(&msg).unwrap();
    shale_store::checkpoint_store_wal(&store).unwrap();

    // Plant an unreferenced orphan blob directly in SQLite.
    let orphan_sha = "b".repeat(64);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
             VALUES (?1, 'image/png', 6, X'4F525048414E')",
            rusqlite::params![orphan_sha],
        )
        .unwrap();
    }

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Initial/synced status reports legacy compaction needed.
    handle.send(AppCommand::SyncWindowState).unwrap();
    let initial_status = recv_until(&mut rx, Duration::from_secs(10), |event| match event {
        CoreEvent::DatabaseMaintenanceStatusUpdated { status } => Some(status),
        _ => None,
    })
    .await;
    assert!(initial_status.legacy_compaction_needed);
    assert!(!initial_status.compaction_in_progress);

    // Run non-destructive attachment blob GC via engine command.
    handle.send(AppCommand::RunAttachmentBlobGc).unwrap();
    let gc_summary = recv_until(&mut rx, Duration::from_secs(10), |event| match event {
        CoreEvent::AttachmentBlobGcFinished { summary } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(gc_summary.orphaned_blobs_deleted, 1);
    assert_eq!(gc_summary.reclaimed_bytes, 6);
    assert!(store.get_attachment_blob(&orphan_sha).unwrap().is_none());
    assert!(store.audit_attachment_blobs().unwrap().is_consistent());

    // Run explicit manual compaction via engine command.
    handle.send(AppCommand::CompactDatabase).unwrap();
    let compact_result = recv_until(&mut rx, Duration::from_secs(15), |event| match event {
        CoreEvent::DatabaseCompactionFinished { result } => Some(result),
        _ => None,
    })
    .await;
    assert!(
        matches!(
            compact_result,
            shale_core::DatabaseCompactionResult::Completed { .. }
                | shale_core::DatabaseCompactionResult::InsufficientSpace { .. }
        ),
        "unexpected compaction result: {compact_result:?}"
    );
    if matches!(
        compact_result,
        shale_core::DatabaseCompactionResult::Completed { .. }
    ) {
        let post_status = store.compaction_status().unwrap();
        assert!(!post_status.legacy_compaction_needed);
    }
}

/// Two windows save from what each of them last saw. A change to one setting must keep what
/// the other window saved in the meantime, reach both windows, and survive a restart.
#[tokio::test]
async fn one_changed_preference_keeps_newer_settings_of_another_window_573_575() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let runtime = tokio::runtime::Handle::current();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &runtime,
        Arc::clone(&store),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let mut other_window = handle.subscribe();

    handle
        .send(AppCommand::SavePreferences {
            preferences: AppPreferences {
                active_theme_name: "Tokyo Night".into(),
                keep_in_tray: true,
                ..AppPreferences::default()
            },
            base: None,
        })
        .unwrap();
    let prompt = Some("Answer in French.".to_owned());
    for change in [
        PreferenceChange::SystemPrompt(prompt.clone()),
        PreferenceChange::MaxTokens(Some(2048)),
        PreferenceChange::ShowTimestamps(false),
    ] {
        handle
            .send(AppCommand::ChangePreference { change })
            .unwrap();
    }

    let is_final = |prefs: &AppPreferences| !prefs.show_timestamps;
    let shown = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } if is_final(&preferences) => Some(preferences),
        _ => None,
    })
    .await;
    assert_eq!(shown.active_theme_name, "Tokyo Night");
    assert_eq!(shown.model_params.system_prompt, prompt);
    assert_eq!(shown.model_params.max_tokens, Some(2048));
    assert!(shown.keep_in_tray);

    let shown_in_other_window = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let CoreEvent::PreferencesLoaded { preferences } = other_window.recv().await.unwrap()
                && is_final(&preferences)
            {
                break preferences;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(shown_in_other_window, shown);
    handle.shutdown_and_wait().await;

    let (_handle, mut rx) = ShaleEngine::spawn_on(&runtime, store, secrets, base_test_config());
    assert_eq!(wait_bootstrap(&mut rx).await, shown);
}

/// The window that sent a change has to learn that it was not saved. Otherwise it would hold
/// on to its value and write it over a newer one from another window.
#[tokio::test]
async fn preference_change_that_cannot_be_saved_is_reported_and_changes_nothing() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("settings.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let stored = AppPreferences {
        active_theme_name: "Tokyo Night".into(),
        ..AppPreferences::default()
    };
    store
        .set_setting_json("ui.preferences.v1", &stored)
        .unwrap();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let database = rusqlite::Connection::open(&db_path).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER refuse_insert BEFORE INSERT ON app_settings
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;
             CREATE TRIGGER refuse_update BEFORE UPDATE ON app_settings
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let change = PreferenceChange::Temperature(Some(1.5));
    handle
        .send(AppCommand::ChangePreference {
            change: change.clone(),
        })
        .unwrap();
    let failed = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferenceChangeFailed { change } => Some(change),
        _ => None,
    })
    .await;
    assert_eq!(failed, change);
    handle.shutdown_and_wait().await;

    // The last write during shutdown must not replace settings that it cannot read.
    database
        .execute_batch(
            "DROP TRIGGER refuse_insert; DROP TRIGGER refuse_update;
             ALTER TABLE app_settings RENAME TO hidden_settings;",
        )
        .unwrap();
    assert!(shale_app::save_preference_changes_after_shutdown(&store, &[change]).is_err());
    database
        .execute_batch("ALTER TABLE hidden_settings RENAME TO app_settings;")
        .unwrap();
    assert_eq!(
        store
            .get_setting_json::<AppPreferences>("ui.preferences.v1")
            .unwrap(),
        Some(stored)
    );
}

/// Two windows pick the same file for two threads. Whatever happens after the dialogs closed, a
/// window only replaces the file that existed when its own dialog, or question, was answered.
#[tokio::test]
async fn picked_exports_of_two_windows_never_replace_an_unseen_file_426() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    let mut windows = Vec::new();
    for title in ["First thread", "Second thread"] {
        handle
            .send(AppCommand::CreateConversation {
                title: Some(title.into()),
                folder_id: None,
                preset_id: None,
                request_id: None,
            })
            .unwrap();
        let id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationCreated { tree, .. } if tree.conversation().title == title => {
                Some(tree.conversation().id)
            }
            _ => None,
        })
        .await;
        windows.push((WindowId::new(), id, title));
    }

    /// The answer of the engine to a picked export.
    enum Answer {
        Written,
        Asked(WindowId, shale_core::FileIdentity),
    }
    let mut request_id = 0;
    for (first, second) in [(0, 1), (1, 0)] {
        for existed in [false, true] {
            // What another program does after the first export: nothing, an edit, or a deletion.
            for between in ["nothing", "changes", "disappears"] {
                let case = format!("window {first} first, existed: {existed}, then {between}");
                let target = export_dir.path().join("notes.md");
                let _ = std::fs::remove_file(&target);
                if existed {
                    std::fs::write(&target, "old").unwrap();
                }
                let read = || std::fs::read_to_string(&target).unwrap();

                // Both dialogs return before either window exports.
                let mut permissions = Vec::new();
                for (window_id, ..) in &windows {
                    request_id += 1;
                    handle
                        .send(AppCommand::CheckSaveDestination {
                            window_id: *window_id,
                            request_id,
                            destination: target.clone(),
                        })
                        .unwrap();
                    let answered = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
                        CoreEvent::SaveDestinationChecked {
                            window_id,
                            request_id,
                            permission,
                        } => Some((window_id, request_id, permission)),
                        _ => None,
                    })
                    .await;
                    assert_eq!((answered.0, answered.1), (*window_id, request_id));
                    assert_eq!(
                        matches!(answered.2, SavePermission::Replace(_)),
                        existed,
                        "{case}"
                    );
                    permissions.push(answered.2);
                }

                let mut export = async |window: usize, permission: SavePermission| {
                    let (window_id, conversation_id, _) = windows[window];
                    let command = AppCommand::ExportConversationToConfirmedPath {
                        window_id,
                        conversation_id,
                        format: ExportFormat::Markdown,
                        destination: target.clone(),
                        permission,
                    };
                    // The engine reports a finished export just before it accepts the next one
                    // for the same thread, so a refused command is sent again.
                    loop {
                        handle.send(command.clone()).unwrap();
                        let answer = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
                            CoreEvent::Notification { title, message, .. } => {
                                match title.as_str() {
                                    "Export Complete" => Some(Some(Answer::Written)),
                                    "Export already running" => Some(None),
                                    _ => panic!("{title}: {message}"),
                                }
                            }
                            CoreEvent::ExportNeedsReplaceConfirmation {
                                window_id,
                                existing,
                                ..
                            } => Some(Some(Answer::Asked(window_id, existing))),
                            _ => None,
                        })
                        .await;
                        if let Some(answer) = answer {
                            break answer;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };

                // The first window finds what its dialog saw.
                let answer = export(first, permissions[first].clone()).await;
                assert!(matches!(answer, Answer::Written), "{case}");
                assert!(read().contains(windows[first].2), "{case}");
                match between {
                    "changes" => std::fs::write(&target, "edited by the user").unwrap(),
                    "disappears" => std::fs::remove_file(&target).unwrap(),
                    _ => {}
                }

                // The second one finds a file that its dialog never saw, or none.
                let answer = export(second, permissions[second].clone()).await;
                if between == "disappears" {
                    assert!(matches!(answer, Answer::Written), "{case}");
                    assert!(read().contains(windows[second].2), "{case}");
                    continue;
                }
                let kept = if between == "changes" {
                    "edited by the user"
                } else {
                    windows[first].2
                };
                let Answer::Asked(asked, existing) = answer else {
                    panic!("{case}: replaced without a question");
                };
                assert_eq!(asked, windows[second].0, "{case}");
                assert!(read().contains(kept), "{case}");

                // While the question is open, the file changes again. The answer does not cover
                // that, so Shale asks once more, and then the answer counts.
                std::fs::write(&target, "changed during the question").unwrap();
                let answer = export(second, SavePermission::Replace(existing)).await;
                let Answer::Asked(_, existing) = answer else {
                    panic!("{case}: the answer was used for another file");
                };
                assert_eq!(read(), "changed during the question", "{case}");
                let answer = export(second, SavePermission::Replace(existing)).await;
                assert!(matches!(answer, Answer::Written), "{case}");
                assert!(read().contains(windows[second].2), "{case}");
            }
        }
    }
    assert_eq!(std::fs::read_dir(export_dir.path()).unwrap().count(), 1);

    handle.shutdown();
}

/// A chat that a folder gave its preset has no parameters of its own, and the preset is not in
/// the file.
#[tokio::test]
async fn a_json_export_says_that_a_chat_is_local_through_its_preset() {
    let dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut preset = shale_core::builtin_presets().remove(0);
    preset.id = shale_core::PresetId::new();
    preset.default_provider = None;
    preset.default_params.local_only = true;
    store.upsert_preset(&preset).unwrap();
    let mut conversation = shale_core::Conversation::new("Private");
    conversation.preset_id = Some(preset.id);
    let conversation_id = conversation.id;
    let message = shale_core::Message::user(conversation_id, None, "secret");
    let tree = shale_core::ConversationTree::from_messages(conversation, vec![message]).unwrap();
    store.save_tree(&tree).unwrap();
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            export_dir_override: Some(dir.path().to_path_buf()),
            ..base_test_config()
        },
    );
    wait_bootstrap(&mut events).await;
    handle
        .send(AppCommand::ExportConversation {
            conversation_id,
            format: ExportFormat::Json,
            destination_path: "private.json".into(),
        })
        .unwrap();
    recv_until(&mut events, Duration::from_secs(20), |event| match event {
        CoreEvent::Notification { title, message, .. } if title.starts_with("Export") => {
            assert_eq!(title, "Export Complete", "{message}");
            Some(())
        }
        _ => None,
    })
    .await;
    let json = std::fs::read_to_string(dir.path().join("private.json")).unwrap();
    let file: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(file["conversation"]["local_only"], true);
    assert_eq!(
        file["conversation"]["model_params"],
        serde_json::Value::Null
    );
    handle.shutdown();
}

#[tokio::test]
async fn json_import_restores_ratings_and_updates_rating_summary_981() {
    use shale_core::{CostPeriod, ModelRatings, RatedReply, ReplyRating, Thumb};

    let dir = tempdir().unwrap();
    let source_store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conv = shale_core::Conversation::new("Rated Export");
    let mut tree = shale_core::ConversationTree::new(conv.clone());
    let q = tree
        .insert_message(shale_core::Message::user(conv.id, None, "Question"))
        .unwrap();
    let reply = shale_core::Message::assistant(
        conv.id,
        Some(q),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Answer",
        shale_core::MessageStatus::Complete,
    );
    let reply_id = tree.insert_message(reply).unwrap();
    source_store.save_tree(&tree).unwrap();
    let rating = ReplyRating::new(Thumb::Up, Some("Helpful"));
    source_store
        .set_reply_rating(
            RatedReply::Message {
                conversation_id: conv.id,
                message_id: reply_id,
            },
            Some(&rating),
        )
        .unwrap();
    let json_path = dir.path().join("rated.json");
    let exported =
        shale_store::export_conversation_json(&source_store.load_tree(conv.id).unwrap()).unwrap();
    std::fs::write(&json_path, exported).unwrap();

    let secrets = Arc::new(MemorySecretStore::new());
    let target_store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&target_store),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut events).await;

    handle
        .send(AppCommand::ImportAuto {
            source_path: json_path.display().to_string(),
            expected_file: None,
        })
        .unwrap();
    let summary_models = recv_until(&mut events, Duration::from_secs(20), |event| match event {
        CoreEvent::RatingSummaryUpdated {
            period: CostPeriod::AllTime,
            by_model,
        } if !by_model.is_empty() => Some(by_model),
        _ => None,
    })
    .await;
    assert_eq!(
        summary_models,
        vec![ModelRatings {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            up: 1,
            down: 0,
        }]
    );
    let loaded = target_store.load_tree(conv.id.to_foreign()).unwrap();
    assert_eq!(loaded.rating(reply_id.to_foreign()), Some(&rating));
    handle.shutdown();
}
