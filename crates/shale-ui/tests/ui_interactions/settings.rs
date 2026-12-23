use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn settings_tab_switching_and_masked_api_key_save_clears_plaintext(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);

        // Switch across Providers, MCP, Appearance, UsageCost
        window.click("settings-nav-Providers", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);
        window.click("settings-nav-MCP Servers", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Mcp);
        window.click("settings-nav-Appearance", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Appearance);
        window.click("settings-nav-Usage & Cost", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::UsageCost);
        window.click("settings-nav-Providers", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);

        // Type synthetic API key into masked Anthropic key InputState and click Save
        let key_input = view
            .read(cx)
            .provider_key_input(ProviderKind::Anthropic)
            .expect("Anthropic key input")
            .clone();
        key_input.update(cx, |s, cx| {
            s.set_value("sk-ant-synthetic-test-key-0001", window, cx);
        });
        window.render_frame(cx);

        window.click("provider-save-Anthropic", cx);

        // Plaintext MUST be immediately cleared from InputState after SaveApiKey emission!
        assert!(
            key_input.read(cx).value().is_empty(),
            "API key plaintext must be cleared immediately after save"
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SaveApiKey {
            provider: ProviderKind::Anthropic,
            ..
        }
    )));
}

#[gpui_kit::test]
fn provider_url_sync_preset_sliders_ollama_detection_and_theme_bootstrap(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Default state starts with local_ollama_detected = false (#29)
        assert!(!view.read(cx).state().local_ollama_detected);

        // ProvidersUpdated syncs custom Ollama base URL into provider_url_inputs (#29)
        let mut custom_providers = shale_core::ProviderConfig::default_configs();
        if let Some(ol) = custom_providers
            .iter_mut()
            .find(|p| p.kind == ProviderKind::Ollama)
        {
            ol.base_url = "http://127.0.0.1:22434".into();
        }
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers: custom_providers,
                    configured_keys: vec![],
                    configured_provider_ids: vec![],
                },
                window,
                cx,
            );
        });
        let url_val = view
            .read(cx)
            .provider_url_input(ProviderKind::Ollama)
            .expect("ollama url input")
            .read(cx)
            .value()
            .to_string();
        assert_eq!(url_val, "http://127.0.0.1:22434");

        // ModelsUpdated alone (e.g. startup fallback catalog) must NOT flip local_ollama_detected (#150)
        let ollama_model = shale_core::ModelInfo {
            id: "llama3.3:70b".into(),
            display_name: "Llama 3.3 70B".into(),
            provider_kind: ProviderKind::Ollama,
            context_window: 131_072,
            max_output_tokens: 8_192,
            supports_vision: false,
            supports_tools: true,
            supports_reasoning: false,
            pricing: None,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider: ProviderKind::Ollama,
                    models: vec![ollama_model.clone()],
                },
                window,
                cx,
            );
        });
        assert!(!view.read(cx).state().local_ollama_detected);

        // Only a real LocalRuntimesDiscovered probe result flips local_ollama_detected to true
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "ollama".into(),
                        display_name: "Ollama".into(),
                        kind: ProviderKind::Ollama,
                        base_url: "http://127.0.0.1:22434".into(),
                        online: true,
                        models: vec![ollama_model],
                        detected_server: Some("Ollama".into()),
                    }],
                },
                window,
                cx,
            );
        });
        assert!(view.read(cx).state().local_ollama_detected);

        // Hotkey preset selection syncs temp_slider, top_p_slider, and max_tokens_input (#29)
        window.press(&mod_shortcut("2"), cx);
        let expected_temp = view
            .read(cx)
            .state()
            .model_params
            .temperature
            .unwrap_or(0.7);
        let slider_temp = view.read(cx).temp_slider().read(cx).value().end();
        assert!((slider_temp - expected_temp).abs() < 0.01);

        // Bootstrap ThemesImported must NOT clobber the active theme (#29)
        let active_before = view.read(cx).state().active_theme_name.clone();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ThemesImported {
                    themes: vec![shale_core::ShaleThemeTokens::gruvbox_dark()],
                },
                window,
                cx,
            );
        });
        assert_eq!(view.read(cx).state().active_theme_name, active_before);
        assert_eq!(view.read(cx).state().custom_themes.len(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn long_citation_paths_and_folder_names_keep_the_line_range_visible(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    for cite in state.message_citations.values_mut().flatten() {
        cite.path = format!("{}/thread.rs", "deeply-nested-directory/".repeat(8));
        cite.folder_name = format!("{}/docs", "long-project-name-".repeat(8));
    }
    // Narrow, but tall enough to show the whole cited message.
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(900.), px(2000.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(0.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        window.click("citation-pill-1", cx);

        for container_id in ["citation-pill-1", "sources-drawer-panel"] {
            let container = window.find(container_id).bounds();
            let lines = window
                .within(container_id)
                .find(("citation-lines", 1_usize))
                .bounds();
            assert!(
                lines.size.width > px(0.)
                    && lines.left() >= container.left()
                    && lines.right() <= container.right(),
                "{container_id}: line range {lines:?} is cut off by {container:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn knowledge_sources_drawer_provider_presets_update_check_and_copy_plain(cx: &mut TestAppContext) {
    // Plain-text Markdown stripper verification
    let plain = shale_ui::strip_markdown_plain("### Heading\n> **Bold** `code` text");
    assert_eq!(plain, "Heading\nBold code text");

    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(220.),
                },
                cx,
            );
        });
        window.render_frame(cx);

        // Clicking `[1]` citation pill expands Sources (2) drawer
        assert!(window.try_find("sources-drawer-panel").is_none());
        assert_eq!(
            window.find("citation-pill-1").label(),
            Some("Citation [1] crates/shale-ui/src/views/thread.rs:44-78, shale")
        );
        window.click("citation-pill-1", cx);
        assert!(window.try_find("sources-drawer-panel").is_some());

        // Clicking Sources toggle collapses it cleanly
        window.click("sources-drawer-toggle", cx);
        assert!(window.try_find("sources-drawer-panel").is_none());

        // Settings -> Providers quick-add Groq preset installs a dedicated Groq provider card
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        window.click("provider-preset-groq", cx);
        let groq_cfg = view
            .read(cx)
            .state()
            .providers
            .iter()
            .find(|c| c.base_url == "https://api.groq.com/openai/v1")
            .expect("groq provider card installed")
            .clone();
        let groq_url = view
            .read(cx)
            .provider_url_input_by_id(groq_cfg.id)
            .expect("groq url input")
            .read(cx)
            .value()
            .to_string();
        assert_eq!(groq_url, "https://api.groq.com/openai/v1");

        // Settings -> General manual privacy-first Check for updates emits CheckForUpdates and renders UpdateCheckCompleted
        window.click("settings-nav-General", cx);
        window.click("settings-check-updates-btn", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::UpToDate {
                        current_version: "0.1.0".into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .update_check_status
                .as_deref()
                .is_some_and(|s| s.contains("up to date"))
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::InstallProviderPreset { preset_id } if preset_id == "groq"
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::CheckForUpdates))
    );
}

#[gpui_kit::test]
fn persisted_preferences_emit_save_and_hydrate_without_feedback_loop(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Mutate theme, font size, sidebar collapse, RAG toggle, send mode, and monthly budget
        window.click("toggle-theme", cx);
        window.click("toggle-sidebar", cx);
        window.click("toggle-sidebar", cx);
        window.click("composer-knowledge-toggle", cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-General", cx);
        window.click("font-size-16", cx);
        window.click("send-mode-mod-enter", cx);
        window.click("general-response-wait-10", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SavePreferences { preferences })
                if preferences.response_header_timeout_secs == 600
        ));
        window.click("settings-nav-Usage & Cost", cx);
        let budget_input = view.read(cx).monthly_budget_input().clone();
        budget_input.update(cx, |s, cx| s.set_value("75.00", window, cx));
        window.render_frame(cx);
        window.click("cost-monthly-budget-save", cx);

        let before_hydrate_saves = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::SavePreferences { .. }))
            .count();
        assert!(
            before_hydrate_saves >= 5,
            "expected >= 5 SavePreferences emissions across user mutations, got {before_hydrate_saves}"
        );

        // Hydrate from CoreEvent::PreferencesLoaded: updates live theme, font scale, send mode, budget WITHOUT emitting SavePreferences loop!
        let loaded = shale_core::AppPreferences {
            active_theme_name: "Tokyo Night".into(),
            is_dark: true,
            ui_font_scale: 15.0 / 14.0,
            send_mode: shale_core::SendMode::EnterSends,
            compact_density: true,
            monthly_budget_usd: 120.0,
            response_header_timeout_secs: 1800,
            knowledge_rag_enabled: false,
            ..Default::default()
        };

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: loaded,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().active_theme_name, "Tokyo Night");
        assert!(view.read(cx).state().compact_density);
        assert_eq!(view.read(cx).state().response_header_timeout_secs, 1800);
        assert!(!view.read(cx).state().knowledge_rag_enabled);
        assert_eq!(view.read(cx).state().send_mode, shale_core::SendMode::EnterSends);
        assert!((view.read(cx).state().monthly_budget_usd - 120.0).abs() < 1e-6);
        assert!((f32::from(cx.theme().font_size) - 15.0).abs() < 0.1);

        let after_hydrate_saves = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::SavePreferences { .. }))
            .count();
        assert_eq!(
            after_hydrate_saves, before_hydrate_saves,
            "PreferencesLoaded hydration must not re-emit SavePreferences"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn multi_instance_provider_presets_local_discovery_and_provider_crud(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);

        // Install BOTH Groq and DeepSeek simultaneously as independent ProviderId instances
        window.click("provider-preset-groq", cx);
        window.click("provider-preset-deepseek", cx);

        let groq_id = view
            .read(cx)
            .state()
            .providers
            .iter()
            .find(|c| c.display_name == "Groq")
            .expect("Groq installed")
            .id;
        let deepseek_id = view
            .read(cx)
            .state()
            .providers
            .iter()
            .find(|c| c.display_name == "DeepSeek")
            .expect("DeepSeek installed")
            .id;
        assert_ne!(groq_id, deepseek_id);

        // Groq and DeepSeek have independent URL and API key inputs keyed by ProviderId
        assert_eq!(
            view.read(cx)
                .provider_url_input_by_id(groq_id)
                .unwrap()
                .read(cx)
                .value()
                .as_ref(),
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(
            view.read(cx)
                .provider_url_input_by_id(deepseek_id)
                .unwrap()
                .read(cx)
                .value()
                .as_ref(),
            "https://api.deepseek.com/v1"
        );

        // Save key ONLY for Groq -> Groq configured, DeepSeek stays unconfigured
        let groq_idx = view
            .read(cx)
            .state()
            .providers
            .iter()
            .position(|c| c.id == groq_id)
            .unwrap();
        let groq_key = view
            .read(cx)
            .provider_key_input_by_id(groq_id)
            .unwrap()
            .clone();
        groq_key.update(cx, |s, cx| s.set_value("gsk-synthetic-test-01", window, cx));
        window.render_frame(cx);
        window.click(
            gpui_kit::SharedString::from(format!("provider-save-Groq-{groq_idx}")),
            cx,
        );

        assert!(
            view.read(cx).state().is_provider_configured(
                view.read(cx)
                    .state()
                    .providers
                    .iter()
                    .find(|c| c.id == groq_id)
                    .unwrap()
            )
        );
        assert!(
            !view.read(cx).state().is_provider_configured(
                view.read(cx)
                    .state()
                    .providers
                    .iter()
                    .find(|c| c.id == deepseek_id)
                    .unwrap()
            )
        );

        // Clear Groq API key -> emits DeleteApiKey
        window.click(
            gpui_kit::SharedString::from(format!("provider-delete-key-Groq-{groq_idx}")),
            cx,
        );
        // Delete DeepSeek provider config -> emits DeleteProviderConfig
        let ds_idx = view
            .read(cx)
            .state()
            .providers
            .iter()
            .position(|c| c.id == deepseek_id)
            .unwrap();
        window.click(
            gpui_kit::SharedString::from(format!("provider-delete-config-DeepSeek-{ds_idx}")),
            cx,
        );

        // Trigger Local Runtime Auto-Discovery and receive discovered runtimes
        window.click("discover-local-runtimes-btn", cx);
        assert!(view.read(cx).state().local_discovery_in_progress);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "lm-studio".into(),
                        display_name: "LM Studio".into(),
                        kind: ProviderKind::LmStudio,
                        base_url: "http://127.0.0.1:1234/v1".into(),
                        online: true,
                        models: vec![],
                        detected_server: Some("LM Studio".into()),
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(!view.read(cx).state().local_discovery_in_progress);
        assert!(window.try_find("discovered-runtime-0").is_some());
        window.click("discovered-runtime-install-0", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::InstallProviderPreset { preset_id } if preset_id == "groq")
    ));
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::InstallProviderPreset { preset_id } if preset_id == "deepseek")
    ));
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::InstallProviderPreset { preset_id } if preset_id == "lm-studio")
    ));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteApiKey { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteProviderConfig { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DiscoverLocalRuntimes))
    );
}

#[gpui_kit::test]
fn knowledge_rag_universal_import_external_config_and_sanitized_export(cx: &mut TestAppContext) {
    // Unit verification of sanitized title-derived export filenames
    assert_eq!(
        shale_ui::sanitized_export_filename(
            "GPUI Virtualized Scroll & MCP Tools",
            shale_core::ExportFormat::Markdown
        ),
        "gpui-virtualized-scroll-&-mcp-tools.md"
    );
    assert_eq!(
        shale_ui::sanitized_export_filename("日本語メモ", shale_core::ExportFormat::Markdown),
        "日本語メモ.md"
    );
    assert_eq!(
        shale_ui::sanitized_export_filename("   ", shale_core::ExportFormat::Json),
        "shale-thread.json"
    );

    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Data", cx);
        assert!(window.try_find("settings-data-view").is_some());

        // 1. Knowledge RAG CRUD: Add, Reindex, Remove
        let kf_input = view.read(cx).knowledge_folder_input().clone();
        kf_input.update(cx, |s, cx| s.set_value("/tmp/my-docs", window, cx));
        window.render_frame(cx);
        window.click("settings-knowledge-add-btn", cx);
        window.click("settings-knowledge-reindex-0", cx);
        window.click("settings-knowledge-remove-0", cx);

        // 2. Universal Auto-Import (8 formats)
        let import_input = view.read(cx).import_path_input().clone();
        import_input.update(cx, |s, cx| {
            s.set_value("/tmp/claude_export.json", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-import-auto-btn", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ImportCompleted {
                    summary: shale_core::ImportSummary {
                        format: "Claude".into(),
                        conversations_imported: 12,
                        messages_imported: 148,
                        skipped: 0,
                        warnings: vec![],
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-import-summary").is_some());

        // 3. External IDE / App Config Import
        let ext_input = view.read(cx).external_config_path_input().clone();
        ext_input.update(cx, |s, cx| {
            s.set_value("/tmp/claude_desktop_config.json", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-import-config-btn", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ExternalConfigImported {
                    source_app: "Claude Desktop".into(),
                    mcp_servers_imported: 3,
                    providers_imported: 1,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-external-config-summary")
                .is_some()
        );

        // 4. Safe title-derived sanitized exports (never bare "conversation.md" / "conversation.json")
        // A double click must export once, because a second export would leave a numbered copy.
        window.double_click("export-md-btn", cx);
        window.double_click("export-json-btn", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter().any(
            |c| matches!(c, AppCommand::AddKnowledgeFolder { path } if path == "/tmp/my-docs")
        )
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::ReindexKnowledgeFolder { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::RemoveKnowledgeFolder { .. }))
    );
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportAuto { source_path } if source_path == "/tmp/claude_export.json")));
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportExternalConfig { source_path } if source_path == "/tmp/claude_desktop_config.json")));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ExportConversation { format: shale_core::ExportFormat::Markdown, destination_path, .. }
        if destination_path == "gpui-virtualized-scroll-&-mcp-tools.md"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ExportConversation { format: shale_core::ExportFormat::Json, destination_path, .. }
        if destination_path == "gpui-virtualized-scroll-&-mcp-tools.json"
    )));
    let exports = cmds
        .iter()
        .filter(|c| matches!(c, AppCommand::ExportConversation { .. }))
        .count();
    assert_eq!(exports, 2, "one export per double-clicked button");
}

#[gpui_kit::test]
fn data_settings_browse_buttons_fill_paths_from_native_pickers_426(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    let (chat_input, config_input, export_input) = cx.update(|cx| {
        let view = view.read(cx);
        (
            view.import_path_input().clone(),
            view.external_config_path_input().clone(),
            view.export_path_input().clone(),
        )
    });
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };

    // Both imports open a single-file picker, and the chosen path lands in the matching field.
    for (button, input, path) in [
        (
            "settings-import-auto-browse-btn",
            &chat_input,
            "/tmp/picked/conversations.json",
        ),
        (
            "settings-import-config-browse-btn",
            &config_input,
            "/tmp/picked/mcp.json",
        ),
    ] {
        assert!(!cx.did_prompt_for_paths());
        click(cx, button);
        assert!(cx.did_prompt_for_paths(), "{button} must open a picker");
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.directories && !options.multiple);
            Some(vec![path.into()])
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| input.read(cx).value().to_string()), path);

        // Cancelling a second prompt keeps the path that is already there.
        click(cx, button);
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| input.read(cx).value().to_string()), path);
    }

    // Export opens a save panel instead.
    let export_path = "/tmp/picked/thread.md";
    click(cx, "settings-export-browse-btn");
    assert!(cx.did_prompt_for_new_path());
    assert!(!cx.did_prompt_for_paths());
    cx.simulate_new_path_selection(|_| Some(export_path.into()));
    cx.run_until_parked();
    assert_eq!(
        cx.update(|cx| export_input.read(cx).value().to_string()),
        export_path
    );

    // Browsing only fills the fields. The existing buttons then submit the chosen paths.
    let is_submit = |c: &AppCommand| {
        matches!(
            c,
            AppCommand::ImportAuto { .. }
                | AppCommand::ImportExternalConfig { .. }
                | AppCommand::ExportConversation { .. }
                | AppCommand::ExportConversationToConfirmedPath { .. }
        )
    };
    assert!(!commands.lock().unwrap().iter().any(is_submit));
    click(cx, "settings-import-auto-btn");
    click(cx, "settings-import-config-btn");
    click(cx, "export-md-btn");
    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportAuto { source_path } if source_path == "/tmp/picked/conversations.json")));
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportExternalConfig { source_path } if source_path == "/tmp/picked/mcp.json")));
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ExportConversationToConfirmedPath { destination, .. } if destination.as_os_str() == export_path)));
}

/// A destination confirmed in the save panel is valid for one export of one thread. Reusing it
/// would silently replace the file that the first export wrote.
#[gpui_kit::test]
fn picked_export_destination_is_used_for_one_export_only_426(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    let export_input = cx.update(|cx| view.read(cx).export_path_input().clone());
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };
    let answer_save_panel = |cx: &mut TestAppContext, path: &'static str| {
        cx.simulate_new_path_selection(|_| Some(path.into()));
        cx.run_until_parked();
    };
    let set_export_path = |cx: &mut TestAppContext, path: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            export_input.update(cx, |s, cx| s.set_value(path, window, cx));
        })
        .unwrap();
    };
    let open_thread = |cx: &mut TestAppContext, title: &str| {
        let tree = ConversationTree::new(Conversation::new(title));
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationLoaded {
                        tree: Box::new(tree),
                    },
                    window,
                    cx,
                );
                v.set_mode(AppMode::Settings, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
    };
    let field = |cx: &mut TestAppContext| cx.update(|cx| export_input.read(cx).value().to_string());
    let exported_paths = || -> Vec<String> {
        commands
            .lock()
            .unwrap()
            .drain(..)
            .filter_map(|c| match c {
                AppCommand::ExportConversation {
                    destination_path, ..
                } => Some(destination_path),
                AppCommand::ExportConversationToConfirmedPath { destination, .. } => {
                    Some(format!("confirmed {}", destination.display()))
                }
                _ => None,
            })
            .collect()
    };

    // The second format must not replace the file that the first one wrote.
    open_thread(cx, "Thread A");
    click(cx, "settings-export-browse-btn");
    answer_save_panel(cx, "/tmp/picked/a.md");
    click(cx, "export-md-btn");
    assert_eq!(field(cx), "");
    click(cx, "export-json-btn");
    assert_eq!(
        exported_paths(),
        ["confirmed /tmp/picked/a.md", "thread-a.json"]
    );

    // Editing a picked path does not make it reusable.
    click(cx, "settings-export-browse-btn");
    answer_save_panel(cx, "/tmp/picked/a.md");
    set_export_path(cx, "/tmp/picked/a2.md");
    click(cx, "export-md-btn");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    click(cx, "export-md-btn");
    assert_eq!(exported_paths(), ["/tmp/picked/a2.md", "thread-a.md"]);

    // An unused destination does not carry over to another thread.
    click(cx, "settings-export-browse-btn");
    answer_save_panel(cx, "/tmp/picked/a.md");
    open_thread(cx, "Thread B");
    assert_eq!(field(cx), "");
    click(cx, "export-md-btn");
    assert_eq!(exported_paths(), ["thread-b.md"]);

    // Neither does one that is confirmed only after the thread changed.
    click(cx, "settings-export-browse-btn");
    open_thread(cx, "Thread C");
    answer_save_panel(cx, "/tmp/picked/b.md");
    assert_eq!(field(cx), "");
    assert!(cx.update(|cx| {
        view.read(cx)
            .state()
            .notifications
            .iter()
            .any(|n| n.title == "Export destination not used")
    }));
    click(cx, "export-md-btn");
    assert_eq!(exported_paths(), ["thread-c.md"]);

    // A path the user typed never went through the panel and stays as before.
    set_export_path(cx, "/tmp/typed/c.md");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    click(cx, "export-md-btn");
    assert_eq!(field(cx), "/tmp/typed/c.md");
    assert_eq!(exported_paths(), ["/tmp/typed/c.md"]);
}

/// The first click uses up a picked destination, so a repeated click would write the default
/// name instead and could replace a file that the user never chose.
#[gpui_kit::test]
fn repeated_export_clicks_write_the_picked_destination_only_426(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    let exports = || {
        let is_export = |c: &AppCommand| {
            matches!(
                c,
                AppCommand::ExportConversation { .. }
                    | AppCommand::ExportConversationToConfirmedPath { .. }
            )
        };
        let mut commands = commands.lock().unwrap();
        commands.drain(..).filter(is_export).collect::<Vec<_>>()
    };
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };
    // A mouse click with a chosen click count: 2 is the second click of a double click, however
    // long the interval in the system settings is.
    let click_with_count = |cx: &mut TestAppContext, id: &'static str, click_count: usize| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let position = window.find(id).bounds().center();
            let down = gpui_kit::MouseDownEvent {
                position,
                click_count,
                ..Default::default()
            };
            let up = gpui_kit::MouseUpEvent {
                position,
                click_count,
                ..Default::default()
            };
            window.dispatch_event(gpui_kit::PlatformInput::MouseDown(down), cx);
            window.render_frame(cx);
            window.dispatch_event(gpui_kit::PlatformInput::MouseUp(up), cx);
        })
        .unwrap();
    };

    for button in ["export-md-btn", "export-json-btn"] {
        // The trailing space is part of the name: without it, this is another file.
        let picked = std::path::PathBuf::from("/tmp/picked/report ");
        click(cx, "settings-export-browse-btn");
        cx.simulate_new_path_selection(|_| Some(picked.clone()));
        cx.run_until_parked();

        click(cx, button);
        // Separate clicks, as from a key press, each within the interval of the one before.
        for _ in 0..3 {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(700));
            click(cx, button);
        }
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        click_with_count(cx, button, 2);

        let written = exports();
        assert!(
            matches!(
                written.as_slice(),
                [AppCommand::ExportConversationToConfirmedPath { destination, .. }]
                    if *destination == picked
            ),
            "{button}: {written:?}"
        );

        // A later single click is a new request.
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        click_with_count(cx, button, 1);
        assert!(matches!(
            exports().as_slice(),
            [AppCommand::ExportConversation { .. }]
        ));

        // So is another path in the field, however soon the click comes.
        cx.update_window(handle.into(), |_, window, cx| {
            let input = view.read(cx).export_path_input().clone();
            input.update(cx, |s, cx| s.set_value("/tmp/pasted/b.md", window, cx));
        })
        .unwrap();
        click_with_count(cx, button, 1);
        click_with_count(cx, button, 1);
        let written = exports();
        assert!(
            matches!(
                written.as_slice(),
                [AppCommand::ExportConversation { destination_path, .. }]
                    if destination_path == "/tmp/pasted/b.md"
            ),
            "{button}: {written:?}"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            let input = view.read(cx).export_path_input().clone();
            input.update(cx, |s, cx| s.set_value("", window, cx));
        })
        .unwrap();
    }
}

/// GPUI can shorten `a.md.md` to `a.md` after the macOS save panel closed, so the panel may never
/// have asked about `a.md`. Shale asks before it replaces such a file.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn picked_name_that_may_be_shortened_is_replaced_only_after_a_question_426(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    // The path and whether replacing was confirmed, for each export sent since the last call.
    let exports = || {
        let mut commands = commands.lock().unwrap();
        commands
            .drain(..)
            .filter_map(|c| match c {
                AppCommand::ExportConversationToConfirmedPath {
                    conversation_id,
                    destination,
                    replace_confirmed,
                    ..
                } => Some((conversation_id, destination, replace_confirmed)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let export_to = |cx: &mut TestAppContext, path: &'static str| {
        for id in ["settings-export-browse-btn", "export-md-btn"] {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click(id, cx);
            })
            .unwrap();
            if cx.did_prompt_for_new_path() {
                cx.simulate_new_path_selection(|_| Some(path.into()));
                cx.run_until_parked();
            }
        }
    };
    let report_existing_file = |cx: &mut TestAppContext, conversation_id, path: &str| {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ExportNeedsReplaceConfirmation {
                        conversation_id,
                        format: shale_core::ExportFormat::Markdown,
                        destination: path.into(),
                    },
                    window,
                    cx,
                );
            });
        })
        .unwrap();
    };

    // GPUI never changes a name into one with two dots, so the panel's own question counts.
    export_to(cx, "/tmp/picked/notes.v2.md");
    let sent = exports();
    let id = sent[0].0;
    assert_eq!(sent, [(id, "/tmp/picked/notes.v2.md".into(), true)]);

    for (answer, resent) in [("Cancel", false), ("Replace", true)] {
        export_to(cx, "/tmp/picked/notes.md");
        assert_eq!(exports(), [(id, "/tmp/picked/notes.md".into(), false)]);
        // Every window gets the event. One that did not send this export stays quiet.
        report_existing_file(cx, id, "/tmp/other/window.md");
        assert!(!cx.has_pending_prompt());

        report_existing_file(cx, id, "/tmp/picked/notes.md");
        let (question, detail) = cx.pending_prompt().expect("Shale asks before replacing");
        assert!(question.contains("notes.md"), "{question}");
        assert!(detail.contains("/tmp/picked"), "{detail}");
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
        let expected = resent.then(|| (id, "/tmp/picked/notes.md".into(), true));
        assert_eq!(exports(), Vec::from_iter(expected));
    }
}

/// The import fields hold text, so a path that is not text would name a missing file.
#[cfg(unix)]
#[gpui_kit::test]
fn picked_import_file_with_a_non_utf8_name_is_reported_426(cx: &mut TestAppContext) {
    use std::os::unix::ffi::OsStringExt as _;

    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-import-auto-browse-btn", cx);
    })
    .unwrap();
    let picked = std::ffi::OsString::from_vec(b"/tmp/chats\xff.json".to_vec());
    cx.simulate_path_prompt_response(|_| Some(vec![picked.into()]));
    cx.run_until_parked();
    cx.update(|cx| {
        let view = view.read(cx);
        assert_eq!(view.import_path_input().read(cx).value(), "");
        let mut notifications = view.state().notifications.iter();
        assert!(notifications.any(|n| n.title == "Cannot import this file"));
    });
}

/// A file name that is not UTF-8 cannot be shown exactly, but it must still be used exactly.
#[cfg(unix)]
#[gpui_kit::test]
fn picked_export_destination_keeps_non_utf8_bytes_426(cx: &mut TestAppContext) {
    use std::os::unix::ffi::OsStringExt as _;

    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, _view, commands) = mount_window(cx, state);
    let picked = std::path::PathBuf::from(std::ffi::OsString::from_vec(
        b"/tmp/a\tb\nc\xff.md".to_vec(),
    ));
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };
    click(cx, "settings-export-browse-btn");
    cx.simulate_new_path_selection(|_| Some(picked.clone()));
    cx.run_until_parked();
    click(cx, "export-md-btn");
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::ExportConversationToConfirmedPath { destination, .. } if *destination == picked
    )));
}

#[gpui_kit::test]
fn settings_general_update_available_banner_and_error_status(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-check-updates-btn", cx);

        // UpdateAvailable renders dedicated banner with release tag and notes
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::UpdateAvailable {
                        current_version: "0.1.0".into(),
                        latest_version: "0.2.0".into(),
                        tag: "v0.2.0".into(),
                        release_url: "https://github.com/nkmohit/shale/releases/tag/v0.2.0".into(),
                        release_notes: "Native LaTeX math and Mermaid diagrams.".into(),
                        asset_name: None,
                        asset_url: None,
                        expected_sha256: None,
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-update-available-banner")
                .is_some()
        );

        // Error clears release banner and displays diagnostic status
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::Error {
                        message: "offline".into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-update-available-banner")
                .is_none()
        );
        assert!(
            view.read(cx)
                .state()
                .update_check_status
                .as_deref()
                .is_some_and(|s| s.contains("offline"))
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::CheckForUpdates))
    );
}

#[gpui_kit::test]
fn issue_150_honest_local_detection_session_only_badges_and_pluralization(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        // 1. Default state + static fallback ModelsUpdated must NOT show Ollama as detected.
        let fallback_ollama = shale_core::ModelInfo {
            id: "llama3.3:70b".into(),
            display_name: "Llama 3.3 70B".into(),
            provider_kind: ProviderKind::Ollama,
            context_window: 131_072,
            max_output_tokens: 8_192,
            supports_vision: false,
            supports_tools: true,
            supports_reasoning: false,
            pricing: None,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider: ProviderKind::Ollama,
                    models: vec![fallback_ollama.clone()],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert!(!view.read(cx).state().local_ollama_detected);
        assert!(
            window.try_find("empty-card-local-dot").is_none(),
            "offline Ollama must not render an online green dot on the empty-state card"
        );
        assert_eq!(
            window.find("empty-card-local-desc").label(),
            Some("Auto-discover Ollama, LM Studio, vLLM & llama.cpp")
        );

        // 2. Settings -> Providers must show "Local · Not detected" (never "Local · 1 models").
        window.click("sidebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("provider-status-Ollama").label(),
            Some("Local · Not detected")
        );

        // 3. Real LocalRuntimesDiscovered with 1 online Ollama model shows exact "Local · 1 model".
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "ollama".into(),
                        display_name: "Ollama".into(),
                        kind: ProviderKind::Ollama,
                        base_url: "http://127.0.0.1:11434".into(),
                        online: true,
                        models: vec![fallback_ollama.clone()],
                        detected_server: Some("Ollama".into()),
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().local_ollama_detected);
        assert_eq!(
            window.find("provider-status-Ollama").label(),
            Some("Local · 1 model")
        );

        // Returning to empty state now shows the online dot and honest runtime count.
        window.click("mode-chat", cx);
        window.render_frame(cx);
        assert!(window.try_find("empty-card-local-dot").is_some());
        assert_eq!(
            window.find("empty-card-local-desc").label(),
            Some("1 local runtime online — ready to chat")
        );

        // 4. Volatile secret store shows "Session only" instead of "Keychain" on provider badges.
        window.click("sidebar-settings", cx);
        let custom_id = shale_core::ProviderId::new();
        let mut providers = shale_core::ProviderConfig::default_configs();
        let custom_idx = providers.len();
        providers.push(shale_core::ProviderConfig {
            id: custom_id,
            kind: ProviderKind::OpenAiCompatible,
            display_name: "OpenRouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            enabled: true,
            keychain_account: "provider:openrouter".into(),
        });
        let custom_models: Vec<shale_core::ModelInfo> = (1..=4)
            .map(|n| shale_core::ModelInfo {
                id: format!("model-{n}"),
                display_name: format!("Model {n}"),
                provider_kind: ProviderKind::OpenAiCompatible,
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: false,
                supports_tools: true,
                supports_reasoning: false,
                pricing: None,
            })
            .collect();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys: vec![ProviderKind::OpenAiCompatible],
                    configured_provider_ids: vec![custom_id],
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: Some(custom_id),
                    provider: ProviderKind::OpenAiCompatible,
                    models: custom_models,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: true,
                    reason: Some("secret service unavailable".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let status_id =
            gpui_kit::SharedString::from(format!("provider-status-OpenRouter-{custom_idx}"));
        let storage_id =
            gpui_kit::SharedString::from(format!("provider-storage-OpenRouter-{custom_idx}"));
        assert_eq!(
            window.find(status_id.clone()).label(),
            Some("Session only · 4 models")
        );
        assert_eq!(
            window.find(storage_id).label(),
            Some("Session only (volatile memory)")
        );

        // Switching to 1 model confirms exact singular "Session only · 1 model".
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: Some(custom_id),
                    provider: ProviderKind::OpenAiCompatible,
                    models: vec![shale_core::ModelInfo {
                        id: "only-model".into(),
                        display_name: "Only Model".into(),
                        provider_kind: ProviderKind::OpenAiCompatible,
                        context_window: 128_000,
                        max_output_tokens: 4_096,
                        supports_vision: false,
                        supports_tools: true,
                        supports_reasoning: false,
                        pricing: None,
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find(status_id).label(),
            Some("Session only · 1 model")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn test_embeddings_button_sends_the_typed_endpoint_without_saving(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.knowledge_embeddings = shale_core::KnowledgeEmbeddingConfig {
        enabled: true,
        endpoint_url: " http://127.0.0.1:11434 ".into(),
        model: "nomic-embed-text".into(),
    };
    let (handle, _view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Data", cx);
        window.click("settings-knowledge-embed-test-btn", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::TestKnowledgeEmbeddings { config }
            if config.endpoint_url == "http://127.0.0.1:11434"
                && config.model == "nomic-embed-text"
    )));
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, AppCommand::SavePreferences { .. }))
    );
}

#[gpui_kit::test]
fn issue_353_settings_presets_actions_stay_in_bounds_at_900x600(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.sidebar_collapsed = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));

    let check_presets_bounds = |window: &gpui_kit::Window,
                                presets: &[shale_core::AssistantPreset],
                                editing: bool,
                                ctx_label: &str| {
        let settings_view = window.find("shale-settings-view").bounds();
        let content_pane = window.find("settings-content-pane").bounds();
        let pane_left: f32 = content_pane.left().into();
        let pane_right: f32 = content_pane.right().into();
        let view_right: f32 = settings_view.right().into();
        assert!(
            pane_right <= view_right + 0.5,
            "{ctx_label}: content pane right ({pane_right:.1}) must stay within settings view ({view_right:.1})"
        );

        // Header actions ("New Preset", "Reset Built-ins")
        let new_btn = assert_in_horizontal_bounds(
            window,
            "settings-new-preset-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        let reset_btn = assert_in_horizontal_bounds(
            window,
            "settings-reset-builtin-presets-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        assert!(
            f32::from(new_btn.right()) <= f32::from(reset_btn.left()) + 0.5
                || f32::from(new_btn.bottom()) <= f32::from(reset_btn.top()) + 0.5,
            "{ctx_label}: New Preset and Reset Built-ins must not overlap"
        );

        // Editor header actions
        assert_in_horizontal_bounds(
            window,
            "settings-save-preset-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        if editing {
            assert_in_horizontal_bounds(
                window,
                "settings-preset-cancel-edit-btn",
                pane_left,
                pane_right,
                ctx_label,
            );
        }

        // Persistent field labels & inputs stay in bounds and retain usable widths
        for label_id in [
            "settings-preset-name-label",
            "settings-preset-desc-label",
            "settings-preset-icon-label",
            "settings-preset-model-label",
            "settings-preset-temp-label",
            "settings-preset-top-p-label",
            "settings-preset-max-tokens-label",
            "settings-preset-reasoning-hint",
            "settings-preset-prompt-label",
        ] {
            assert_in_horizontal_bounds(window, label_id, pane_left, pane_right, ctx_label);
        }
        let desc_bounds = assert_in_horizontal_bounds(
            window,
            "settings-preset-desc-input",
            pane_left,
            pane_right,
            ctx_label,
        );
        let model_bounds = assert_in_horizontal_bounds(
            window,
            "settings-preset-model-input",
            pane_left,
            pane_right,
            ctx_label,
        );
        assert!(
            f32::from(desc_bounds.size.width) >= 220.0,
            "{ctx_label}: preset description input must not be crushed to a fragment (got {:.1}px)",
            f32::from(desc_bounds.size.width)
        );
        assert!(
            f32::from(model_bounds.size.width) >= 220.0,
            "{ctx_label}: preset model input must not be crushed to a fragment (got {:.1}px)",
            f32::from(model_bounds.size.width)
        );
        for input_id in [
            "settings-preset-name-input",
            "settings-preset-icon-input",
            "settings-preset-temp-input",
            "settings-preset-top-p-input",
            "settings-preset-max-tokens-input",
        ] {
            let b = assert_in_horizontal_bounds(window, input_id, pane_left, pane_right, ctx_label);
            assert!(
                f32::from(b.size.width) >= 95.0,
                "{ctx_label}: input {input_id} must remain usable (got {:.1}px)",
                f32::from(b.size.width)
            );
        }

        // Hotkey, provider, and reasoning effort pills
        assert_in_horizontal_bounds(
            window,
            "settings-preset-slot-none",
            pane_left,
            pane_right,
            ctx_label,
        );
        for slot in 1u8..=9 {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-preset-slot-{slot}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
        assert_in_horizontal_bounds(
            window,
            "settings-preset-provider-auto",
            pane_left,
            pane_right,
            ctx_label,
        );
        for &prov in ProviderKind::ALL {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!(
                    "settings-preset-provider-{}",
                    prov.display_name()
                )),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
        for effort in ["Off", "Low", "Med", "High"] {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-preset-effort-{effort}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }

        // Every preset card row action button
        for (idx, preset) in presets.iter().enumerate() {
            assert_in_horizontal_bounds(
                window,
                (
                    "settings-select-preset",
                    preset.id.as_uuid().as_u128() as usize,
                ),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-edit-preset-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-duplicate-preset-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-delete-preset-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let presets = view.read(cx).state().presets.clone();
        assert!(!presets.is_empty());

        // 1. 900x600 at 100% scale with sidebar open
        check_presets_bounds(window, &presets, false, "900x600 @ 100%");
        assert!(window.find("settings-new-preset-btn").visible());
        assert!(window.find("settings-reset-builtin-presets-btn").visible());

        // 2. 900x600 at 140% scale with sidebar open (default + editing states)
        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        check_presets_bounds(window, &presets, false, "900x600 @ 140%");
        assert!(window.find("settings-new-preset-btn").visible());
        assert!(window.find("settings-reset-builtin-presets-btn").visible());

        // Header actions remain clickable inside the 900x600 @ 140% viewport
        window.click("settings-new-preset-btn", cx);
        window.render_frame(cx);
        window.click("settings-reset-builtin-presets-btn", cx);
        window.render_frame(cx);

        // Scroll to the preset list and enter Edit mode to verify Edit header actions stay in bounds
        scroll_settings_until_visible(window, "settings-edit-preset-0", cx);
        window.click("settings-edit-preset-0", cx);
        window.render_frame(cx);
        check_presets_bounds(window, &presets, true, "900x600 @ 140% (editing)");
    })
    .unwrap();

    // 3. Wide viewport (1440x900 @ 100%) stays crisp on a single row for header actions and inputs
    cx.simulate_window_resize(handle.into(), size(px(1440.), px(900.)));
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        let presets = view.read(cx).state().presets.clone();
        check_presets_bounds(window, &presets, false, "1440x900 @ 100%");

        let name_b = window.find("settings-preset-name-input").bounds();
        let desc_b = window.find("settings-preset-desc-input").bounds();
        let icon_b = window.find("settings-preset-icon-input").bounds();
        assert!(
            (f32::from(name_b.top()) - f32::from(desc_b.top())).abs() < 2.0
                && (f32::from(desc_b.top()) - f32::from(icon_b.top())).abs() < 2.0,
            "at 1440x900 preset identity fields should stay on one crisp horizontal row"
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::SavePreset { .. })),
        "clicking Reset Built-ins at 900x600 @ 140% must emit SavePreset commands"
    );
}
