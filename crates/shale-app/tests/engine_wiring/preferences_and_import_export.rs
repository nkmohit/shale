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
            overwrite_existing: false,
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
            overwrite_existing: false,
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
            overwrite_existing: false,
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
                overwrite_existing: false,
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

/// Waits for the next success notification titled `expected` and returns its message.
async fn recv_success_message(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    expected: &str,
) -> String {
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
            })
            .unwrap();
        let id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationLoaded { tree } if tree.conversation().title == title => {
                Some(tree.conversation().id)
            }
            _ => None,
        })
        .await;
        conversation_ids.push(id);
    }
    let export = |index: usize, destination_path: String, overwrite_existing: bool| {
        handle
            .send(AppCommand::ExportConversation {
                conversation_id: conversation_ids[index],
                format: ExportFormat::Markdown,
                destination_path,
                overwrite_existing,
            })
            .unwrap();
    };
    for index in [0, 1] {
        export(index, String::new(), false);
        recv_success_message(&mut rx, "Export Complete").await;
    }
    assert!(read("日本語メモ.md").contains("日本語メモ"));
    assert!(read("привет.md").contains("Привет"));

    // 2. A second default export gets its own file, and the message says so. A default
    // path is never replaced, even if the flag is set.
    std::fs::write(path_of("привет.md"), "edited by the user").unwrap();
    for (destination, overwrite, expected) in [
        ("", false, "привет (2).md"),
        ("привет.md", true, "привет (3).md"),
    ] {
        export(1, destination.into(), overwrite);
        let message = recv_success_message(&mut rx, "Export Complete").await;
        assert!(message.contains(expected), "{message}");
        assert!(message.contains("kept the existing file привет.md"));
        assert!(read(expected).contains("Привет"));
    }
    assert_eq!(read("привет.md"), "edited by the user");

    // 3. An absolute path is replaced only once the user confirmed it.
    let absolute = path_of("привет.md").to_string_lossy().into_owned();
    export(1, absolute.clone(), false);
    recv_success_message(&mut rx, "Export Complete").await;
    assert_eq!(read("привет.md"), "edited by the user");
    export(1, absolute, true);
    recv_success_message(&mut rx, "Export Complete").await;
    assert!(read("привет.md").contains("Привет"));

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
        })
        .unwrap();
    let conversation_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().title == title => {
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
                overwrite_existing: false,
            })
            .unwrap();
        let message = recv_success_message(&mut rx, "Export Complete").await;
        assert!(message.contains("trip-plan"), "{message}");
    }

    handle.shutdown();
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
