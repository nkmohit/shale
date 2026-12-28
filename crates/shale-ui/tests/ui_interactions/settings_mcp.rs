use super::helpers::*;
use super::*;
use shale_core::ExternalAppKind;

#[gpui_kit::test]
fn settings_mcp_and_presets_crud_emits_typed_commands(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);

        // MCP Add & Delete
        window.click("settings-nav-MCP Servers", cx);
        let mcp_name = view.read(cx).new_mcp_name_input().clone();
        let mcp_cmd = view.read(cx).new_mcp_cmd_input().clone();
        mcp_name.update(cx, |s, cx| s.set_value("memory", window, cx));
        mcp_cmd.update(cx, |s, cx| s.set_value("npx -y mcp-memory", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.click("settings-mcp-delete-0", cx);
        window.click("delete-confirm-accept", cx);

        // Presets Save & Delete
        window.click("settings-nav-Presets", cx);
        let preset_name = view.read(cx).new_preset_name_input().clone();
        let preset_prompt = view.read(cx).new_preset_prompt_input().clone();
        preset_name.update(cx, |s, cx| s.set_value("SQL Architect", window, cx));
        preset_prompt.update(cx, |s, cx| {
            s.set_value("Optimize SQLite WAL queries.", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.click("settings-delete-preset-0", cx);
        window.click("delete-confirm-accept", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::SaveMcpServer { config } if config.name == "memory"))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteMcpServer { .. }))
    );
    assert!(
        cmds.iter().any(
            |c| matches!(c, AppCommand::SavePreset { preset } if preset.name == "SQL Architect")
        )
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeletePreset { .. }))
    );
}

#[gpui_kit::test]
fn settings_mcp_empty_state_add_edit_secrets_delete_and_import_flow(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Helpful empty state + docs link + import card visible when zero MCP servers exist
        assert!(window.try_find("settings-mcp-empty-state").is_some());
        assert!(window.try_find("settings-mcp-docs-link").is_some());
        assert!(window.try_find("settings-mcp-server-list").is_none());
        assert!(window.try_find("settings-mcp-import-card").is_some());

        // 2. Add Stdio server with command, quoted path arg containing spaces, and masked env secrets
        let name_in = view.read(cx).new_mcp_name_input().clone();
        let cmd_in = view.read(cx).new_mcp_cmd_input().clone();
        let args_in = view.read(cx).new_mcp_args_input().clone();

        name_in.update(cx, |s, cx| s.set_value("Filesystem", window, cx));
        cmd_in.update(cx, |s, cx| s.set_value("npx", window, cx));
        args_in.update(cx, |s, cx| {
            s.set_value(
                "-y @modelcontextprotocol/server-filesystem '/tmp/my dir'",
                window,
                cx,
            )
        });
        assert_eq!(view.read(cx).mcp_secret_row_count(), 1);
        let k0 = view.read(cx).mcp_secret_key_input(0).unwrap().clone();
        let v0 = view.read(cx).mcp_secret_value_input(0).unwrap().clone();
        k0.update(cx, |s, cx| s.set_value("GITHUB_TOKEN", window, cx));
        v0.update(cx, |s, cx| s.set_value("ghp_secret_123", window, cx));
        window.click("settings-mcp-secret-add-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).mcp_secret_row_count(), 2);
        let k1 = view.read(cx).mcp_secret_key_input(1).unwrap().clone();
        let v1 = view.read(cx).mcp_secret_value_input(1).unwrap().clone();
        k1.update(cx, |s, cx| s.set_value("LOG_LEVEL", window, cx));
        v1.update(cx, |s, cx| s.set_value("debug", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);

        // Empty state disappears; UI state holds ONLY redacted secrets (never plaintext) and form resets
        assert!(window.try_find("settings-mcp-empty-state").is_none());
        assert!(window.try_find("settings-mcp-server-list").is_some());
        assert_eq!(view.read(cx).mcp_secret_row_count(), 1);
        assert_eq!(
            view.read(cx)
                .mcp_secret_value_input(0)
                .unwrap()
                .read(cx)
                .value(),
            ""
        );
        {
            let servers = &view.read(cx).state().mcp_servers;
            assert_eq!(servers.len(), 1);
            assert!(matches!(
                &servers[0].0.transport,
                shale_core::McpTransport::Stdio { env, .. }
                    if env.get("GITHUB_TOKEN").map(String::as_str) == Some("")
                        && env.get("LOG_LEVEL").map(String::as_str) == Some("")
            ));
        }

        // 3. Edit existing Stdio server: args with spaces are quoted on load and round-trip losslessly;
        //    preserve GITHUB_TOKEN (leave masked value blank), drop LOG_LEVEL, add EXTRA_SECRET
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), Some("filesystem"));
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Stdio
        );
        assert_eq!(name_in.read(cx).value(), "Filesystem");
        assert_eq!(cmd_in.read(cx).value(), "npx");
        assert_eq!(
            args_in.read(cx).value(),
            "-y @modelcontextprotocol/server-filesystem '/tmp/my dir'"
        );
        assert_eq!(view.read(cx).mcp_secret_row_count(), 2);
        // BTreeMap ordering: row 0 = GITHUB_TOKEN, row 1 = LOG_LEVEL
        assert_eq!(
            view.read(cx)
                .mcp_secret_key_input(0)
                .unwrap()
                .read(cx)
                .value(),
            "GITHUB_TOKEN"
        );
        assert_eq!(
            view.read(cx)
                .mcp_secret_value_input(0)
                .unwrap()
                .read(cx)
                .value(),
            ""
        );
        assert_eq!(
            view.read(cx)
                .mcp_secret_key_input(1)
                .unwrap()
                .read(cx)
                .value(),
            "LOG_LEVEL"
        );

        name_in.update(cx, |s, cx| s.set_value("Filesystem Local", window, cx));
        // Remove LOG_LEVEL (row 1) and add EXTRA_SECRET
        window.click("settings-mcp-secret-remove-1", cx);
        window.click("settings-mcp-secret-add-btn", cx);
        window.render_frame(cx);
        let ek = view.read(cx).mcp_secret_key_input(1).unwrap().clone();
        let ev = view.read(cx).mcp_secret_value_input(1).unwrap().clone();
        ek.update(cx, |s, cx| s.set_value("EXTRA_SECRET", window, cx));
        ev.update(cx, |s, cx| s.set_value("fresh_val", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);

        assert_eq!(view.read(cx).editing_mcp_server_id(), None);
        {
            let servers = &view.read(cx).state().mcp_servers;
            assert_eq!(servers.len(), 1);
            assert_eq!(servers[0].0.name, "Filesystem Local");
            assert!(matches!(
                &servers[0].0.transport,
                shale_core::McpTransport::Stdio { args, env, .. }
                    if args == &vec![
                        "-y".to_owned(),
                        "@modelcontextprotocol/server-filesystem".to_owned(),
                        "/tmp/my dir".to_owned(),
                    ]
                        && env.get("GITHUB_TOKEN").map(String::as_str) == Some("")
                        && env.get("EXTRA_SECRET").map(String::as_str) == Some("")
                        && !env.contains_key("LOG_LEVEL")
            ));
        }

        // 4. Entering an https:// URL while Stdio is selected does NOT silently switch to HTTP
        name_in.update(cx, |s, cx| s.set_value("GitHub MCP", window, cx));
        cmd_in.update(cx, |s, cx| {
            s.set_value("https://api.githubcopilot.com/mcp", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().mcp_servers.len(),
            1,
            "HTTP URL under Stdio mode must not silently create an HTTP server"
        );

        // Switch explicitly to HTTP, add header secrets, then enter Edit and Cancel
        window.click("settings-mcp-transport-http", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Http
        );
        assert!(window.try_find("settings-mcp-args-input").is_none());

        let hk0 = view.read(cx).mcp_secret_key_input(0).unwrap().clone();
        let hv0 = view.read(cx).mcp_secret_value_input(0).unwrap().clone();
        hk0.update(cx, |s, cx| s.set_value("Authorization", window, cx));
        hv0.update(cx, |s, cx| s.set_value("Bearer ghp_hdr_tok", window, cx));
        window.click("settings-mcp-secret-add-btn", cx);
        window.render_frame(cx);
        let hk1 = view.read(cx).mcp_secret_key_input(1).unwrap().clone();
        let hv1 = view.read(cx).mcp_secret_value_input(1).unwrap().clone();
        hk1.update(cx, |s, cx| s.set_value("X-Custom", window, cx));
        hv1.update(cx, |s, cx| s.set_value("val1", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mcp_servers.len(), 2);

        window.click("settings-mcp-edit-1", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), Some("github-mcp"));
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Http
        );
        assert_eq!(
            view.read(cx)
                .mcp_secret_key_input(0)
                .unwrap()
                .read(cx)
                .value(),
            "Authorization"
        );
        window.click("settings-mcp-cancel-edit-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), None);
        assert_eq!(name_in.read(cx).value(), "");

        // 5. Stale edit is cleared if McpServersUpdated removes the server being edited
        window.click("settings-mcp-edit-1", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), Some("github-mcp"));
        let remaining_only_first = vec![view.read(cx).state().mcp_servers[0].clone()];
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::McpServersUpdated {
                    servers: remaining_only_first,
                    tools: vec![],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), None);

        // 6. Delete while editing clears edit mode; deleting last server restores empty state
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), Some("filesystem"));
        window.click("settings-mcp-delete-0", cx);
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_mcp_server_id(), None);
        assert!(view.read(cx).state().mcp_servers.is_empty());
        assert!(window.try_find("settings-mcp-empty-state").is_some());

        // 7. Direct Import buttons (Claude Desktop, Cursor, VS Code, Zed) + Custom path
        scroll_settings_until_visible(window, "settings-mcp-import-claude-btn", cx);
        window.click("settings-mcp-import-claude-btn", cx);
        window.click("settings-mcp-import-cursor-btn", cx);
        window.click("settings-mcp-import-vscode-btn", cx);
        window.click("settings-mcp-import-zed-btn", cx);

        let ext_in = view.read(cx).external_config_path_input().clone();
        ext_in.update(cx, |s, cx| s.set_value("/tmp/custom-mcp.json", window, cx));
        window.render_frame(cx);
        scroll_settings_until_visible(window, "settings-mcp-import-custom-btn", cx);
        window.click("settings-mcp-import-custom-btn", cx);

        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::ExternalConfigImported {
                    source_app: "Claude Desktop".into(),
                    mcp_servers_imported: 1,
                    providers_imported: 1,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-mcp-import-summary").is_some());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();

    // Verify Add Stdio command carried real env secrets
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SaveMcpServer { config }
            if config.id == "filesystem"
                && config.name == "Filesystem"
                && matches!(
                    &config.transport,
                    shale_core::McpTransport::Stdio { command, args, env }
                        if command == "npx"
                            && args == &vec![
                                "-y".to_owned(),
                                "@modelcontextprotocol/server-filesystem".to_owned(),
                                "/tmp/my dir".to_owned(),
                            ]
                            && env.get("GITHUB_TOKEN").map(String::as_str) == Some("ghp_secret_123")
                            && env.get("LOG_LEVEL").map(String::as_str) == Some("debug")
                )
    )));

    // Verify Edit Stdio command preserved `/tmp/my dir` arg intact + blank GITHUB_TOKEN + EXTRA_SECRET
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SaveMcpServer { config }
            if config.id == "filesystem"
                && config.name == "Filesystem Local"
                && matches!(
                    &config.transport,
                    shale_core::McpTransport::Stdio { command, args, env }
                        if command == "npx"
                            && args == &vec![
                                "-y".to_owned(),
                                "@modelcontextprotocol/server-filesystem".to_owned(),
                                "/tmp/my dir".to_owned(),
                            ]
                            && env.get("GITHUB_TOKEN").map(String::as_str) == Some("")
                            && env.get("EXTRA_SECRET").map(String::as_str) == Some("fresh_val")
                            && !env.contains_key("LOG_LEVEL")
                )
    )));

    // Verify Add HTTP command carried header secrets
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SaveMcpServer { config }
            if config.id == "github-mcp"
                && matches!(
                    &config.transport,
                    shale_core::McpTransport::Http { url, headers }
                        if url == "https://api.githubcopilot.com/mcp"
                            && headers.get("Authorization").map(String::as_str) == Some("Bearer ghp_hdr_tok")
                            && headers.get("X-Custom").map(String::as_str) == Some("val1")
                )
    )));

    // Verify Delete command
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::DeleteMcpServer { server_id } if server_id == "filesystem"
    )));

    // Direct import buttons name the app; the engine resolves its platform-specific path.
    let imported_apps: Vec<ExternalAppKind> = cmds
        .iter()
        .filter_map(|c| match c {
            AppCommand::ImportDefaultExternalConfig { app } => Some(*app),
            _ => None,
        })
        .collect();
    assert_eq!(
        imported_apps,
        [
            ExternalAppKind::ClaudeDesktop,
            ExternalAppKind::Cursor,
            ExternalAppKind::VsCode,
            ExternalAppKind::Zed,
        ]
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ImportExternalConfig { source_path, .. } if source_path == "/tmp/custom-mcp.json"
    )));
}

#[gpui_kit::test]
fn mcp_settings_form_validates_and_roundtrips_tool_timeout(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let name_in = view.read(cx).new_mcp_name_input().clone();
        let cmd_in = view.read(cx).new_mcp_cmd_input().clone();
        let timeout_in = view.read(cx).new_mcp_timeout_input().clone();

        // 1. Rejects out-of-range timeout (0 or > 600) without saving
        name_in.update(cx, |s, cx| s.set_value("Builder", window, cx));
        cmd_in.update(cx, |s, cx| s.set_value("cargo-mcp", window, cx));
        timeout_in.update(cx, |s, cx| s.set_value("999", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().mcp_servers.is_empty());
        assert!(commands.lock().unwrap().is_empty());

        // 2. Accepts valid custom timeout (180s) and emits SaveMcpServer with tool_timeout_secs = Some(180)
        timeout_in.update(cx, |s, cx| s.set_value("180", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert_eq!(timeout_in.read(cx).value(), "");
        assert_eq!(view.read(cx).state().mcp_servers.len(), 1);
        assert_eq!(
            view.read(cx).state().mcp_servers[0].0.tool_timeout_secs,
            Some(180)
        );
        {
            let cmds = commands.lock().unwrap();
            assert!(cmds.iter().any(|c| matches!(
                c,
                AppCommand::SaveMcpServer { config }
                    if config.name == "Builder" && config.tool_timeout_secs == Some(180)
            )));
        }

        // 3. Editing reloads "180" into the timeout input, and clearing it reverts to None
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(timeout_in.read(cx).value(), "180");

        timeout_in.update(cx, |s, cx| s.set_value("", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().mcp_servers[0].0.tool_timeout_secs,
            None
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_mcp_transport_toggle_updates_placeholders_and_preserves_inputs(
    cx: &mut TestAppContext,
) {
    const STDIO_TARGET_HINT: &str = "npx";
    const HTTP_TARGET_HINT: &str = "https://mcp.example.com/mcp";
    const STDIO_KEY_HINT: &str = "e.g. GITHUB_TOKEN";
    const HTTP_KEY_HINT: &str = "e.g. Authorization";

    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let name_in = view.read(cx).new_mcp_name_input().clone();
        let cmd_in = view.read(cx).new_mcp_cmd_input().clone();
        let key0 = view.read(cx).mcp_secret_key_input(0).unwrap().clone();
        let val0 = view.read(cx).mcp_secret_value_input(0).unwrap().clone();

        // 1. Initial Stdio mode shows command & env-var hints (no HTTP URL example)
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Stdio
        );
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            STDIO_TARGET_HINT
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(STDIO_TARGET_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-cmd-label").label(),
            Some("Command")
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").label(),
            Some("MCP local command")
        );
        assert!(window.try_find("settings-mcp-args-input").is_some());
        assert_eq!(
            window.find("settings-mcp-secret-key-label-0").label(),
            Some("Variable name")
        );
        assert_eq!(
            key0.read(cx).presentation().placeholder().as_ref(),
            STDIO_KEY_HINT
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            Some(STDIO_KEY_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").label(),
            Some("MCP environment variable name 0")
        );
        assert!(val0.read(cx).presentation().is_masked());

        // 2. Switch to HTTP: endpoint and existing secret row refresh to URL & HTTP header hints
        window.click("settings-mcp-transport-http", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Http
        );
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            HTTP_TARGET_HINT
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(HTTP_TARGET_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-cmd-label").label(),
            Some("Remote URL")
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").label(),
            Some("MCP remote URL")
        );
        assert!(window.try_find("settings-mcp-args-input").is_none());
        assert_eq!(
            window.find("settings-mcp-secret-key-label-0").label(),
            Some("Header name")
        );
        assert_eq!(
            key0.read(cx).presentation().placeholder().as_ref(),
            HTTP_KEY_HINT
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            Some(HTTP_KEY_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").label(),
            Some("MCP HTTP header name 0")
        );
        assert!(val0.read(cx).presentation().is_masked());

        // 3. Newly added header row in HTTP mode matches the refreshed existing row hint
        window.click("settings-mcp-secret-add-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).mcp_secret_row_count(), 2);
        let key1 = view.read(cx).mcp_secret_key_input(1).unwrap().clone();
        let val1 = view.read(cx).mcp_secret_value_input(1).unwrap().clone();
        assert_eq!(
            key1.read(cx).presentation().placeholder().as_ref(),
            HTTP_KEY_HINT
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-1").placeholder(),
            Some(HTTP_KEY_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            window.find("settings-mcp-secret-key-1").placeholder()
        );
        assert!(val1.read(cx).presentation().is_masked());

        // 4. Switch back to Stdio without saving or entering secrets: all rows & endpoint revert
        window.click("settings-mcp-transport-stdio", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Stdio
        );
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            STDIO_TARGET_HINT
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(STDIO_TARGET_HINT)
        );
        assert!(window.try_find("settings-mcp-args-input").is_some());
        assert_eq!(
            key0.read(cx).presentation().placeholder().as_ref(),
            STDIO_KEY_HINT
        );
        assert_eq!(
            key1.read(cx).presentation().placeholder().as_ref(),
            STDIO_KEY_HINT
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            Some(STDIO_KEY_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-1").placeholder(),
            Some(STDIO_KEY_HINT)
        );

        // 5. User-typed values & masked secrets are preserved across mode toggles and validated
        name_in.update(cx, |s, cx| s.set_value("Remote Docs", window, cx));
        cmd_in.update(cx, |s, cx| {
            s.set_value("https://mcp.example.com/v1", window, cx)
        });
        key0.update(cx, |s, cx| s.set_value("Authorization", window, cx));
        val0.update(cx, |s, cx| s.set_value("Bearer top_secret_val", window, cx));
        window.render_frame(cx);

        // Stdio mode rejects an https:// URL without saving
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().mcp_servers.is_empty());
        assert!(commands.lock().unwrap().is_empty());

        // Switching to HTTP preserves typed endpoint & masked secret without exposing secret
        window.click("settings-mcp-transport-http", cx);
        window.render_frame(cx);
        assert_eq!(cmd_in.read(cx).value(), "https://mcp.example.com/v1");
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            HTTP_TARGET_HINT
        );
        assert_eq!(key0.read(cx).value(), "Authorization");
        assert_eq!(
            key0.read(cx).presentation().placeholder().as_ref(),
            HTTP_KEY_HINT
        );
        assert_eq!(val0.read(cx).value(), "Bearer top_secret_val");
        assert!(val0.read(cx).presentation().is_masked());

        // HTTP mode rejects a non-URL stdio command
        cmd_in.update(cx, |s, cx| {
            s.set_value("npx -y @modelcontextprotocol/server-memory", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().mcp_servers.is_empty());
        assert!(commands.lock().unwrap().is_empty());

        // Restoring a valid HTTPS URL saves cleanly and resets transport + placeholders to Stdio
        cmd_in.update(cx, |s, cx| {
            s.set_value("https://mcp.example.com/v1", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().mcp_servers.len(), 1);
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Stdio
        );
        assert_eq!(cmd_in.read(cx).value(), "");
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            STDIO_TARGET_HINT
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(STDIO_TARGET_HINT)
        );
        assert_eq!(view.read(cx).mcp_secret_row_count(), 1);
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            Some(STDIO_KEY_HINT)
        );

        // 6. Editing the HTTP server loads HTTP placeholders; cancelling resets back to Stdio
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Http
        );
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            HTTP_TARGET_HINT
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(HTTP_TARGET_HINT)
        );
        // Clearing endpoint while editing HTTP server still displays the HTTP URL hint
        cmd_in.update(cx, |s, cx| s.set_value("", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(HTTP_TARGET_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            Some(HTTP_KEY_HINT)
        );
        let edit_val0 = view.read(cx).mcp_secret_value_input(0).unwrap().clone();
        assert!(edit_val0.read(cx).presentation().is_masked());
        assert_eq!(
            edit_val0.read(cx).presentation().placeholder().as_ref(),
            "Leave blank to keep existing secret"
        );

        // Cancel edit restores Stdio transport and Stdio placeholders cleanly
        window.click("settings-mcp-cancel-edit-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).mcp_form_transport(),
            shale_ui::McpFormTransport::Stdio
        );
        assert_eq!(
            cmd_in.read(cx).presentation().placeholder().as_ref(),
            STDIO_TARGET_HINT
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some(STDIO_TARGET_HINT)
        );
        assert_eq!(
            window.find("settings-mcp-secret-key-0").placeholder(),
            Some(STDIO_KEY_HINT)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_keybindings_global_hotkey_recorder_and_portal_diagnostics(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        // Open Settings -> Keybindings.
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-Keybindings", cx);
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Keybindings);
        assert!(window.try_find("global-hotkey-settings-card").is_some());
        assert!(window.try_find("global-hotkey-status-badge").is_some());
        assert!(window.try_find("global-hotkey-current-chip").is_some());
        assert!(window.try_find("global-hotkey-record-btn").is_some());
        // Shale has no tray icon, so Settings must not offer to stay resident without one.
        assert!(window.try_find("keep-in-tray-switch").is_none());
        assert!(window.try_find("global-hotkey-diagnostics-panel").is_some());
        assert!(window.try_find("global-hotkey-conflict-banner").is_none());

        // 1. Clicking "Re-probe portal" emits AppCommand::RefreshGlobalHotkeyStatus.
        window.click("global-hotkey-refresh-btn", cx);
        window.render_frame(cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::RefreshGlobalHotkeyStatus)),
            "clicking Re-probe portal must emit RefreshGlobalHotkeyStatus"
        );

        // 2. Receiving Degraded Wayland portal diagnostics updates status state cleanly.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::GlobalHotkeyStatusUpdated {
                    status: shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Degraded,
                        backend: "Wayland XDG GlobalShortcuts Portal".into(),
                        shortcut: "Ctrl+Shift+Space".into(),
                        portal_trigger_description: None,
                        diagnostic: Some("org.freedesktop.portal.GlobalShortcuts not found".into()),
                        fallback_instructions: Some(
                            "Install xdg-desktop-portal-hyprland or bind `shale --quick-ask`."
                                .into(),
                        ),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_hotkey_status.state,
            shale_core::GlobalHotkeyState::Degraded
        );
        assert!(window.try_find("global-hotkey-diagnostics-panel").is_some());

        // 3. Preset button Alt+Space requests a rebind. The engine saves the shortcut only
        // once the system accepts it, so nothing is persisted or shown as current yet.
        let previous_shortcut = view.read(cx).state().global_quick_ask_shortcut.clone();
        assert_ne!(previous_shortcut, "Alt+Space");
        commands.lock().unwrap().clear();
        window.click("global-hotkey-preset-alt-space", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_quick_ask_shortcut,
            previous_shortcut
        );
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SavePreferences { .. })),
            "a shortcut the system may still reject must not be persisted"
        );
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::RebindGlobalShortcut { shortcut } if shortcut == "Alt+Space"
            )),
            "Alt+Space preset must emit RebindGlobalShortcut"
        );
        // The engine confirms an accepted rebind with the saved preferences.
        let mut accepted = view.read(cx).state().to_preferences();
        accepted.global_quick_ask_shortcut = "Alt+Space".into();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: accepted,
                },
                window,
                cx,
            );
        });
        assert_eq!(view.read(cx).state().global_quick_ask_shortcut, "Alt+Space");

        // 4. Interactive shortcut recorder detects conflicts with built-in shortcuts (Ctrl+K / Cmd+K).
        commands.lock().unwrap().clear();
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().recording_global_shortcut);

        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().recording_global_shortcut);
        assert!(
            view.read(cx)
                .state()
                .global_shortcut_conflict
                .as_deref()
                .is_some_and(|m| m.contains("Command Palette"))
        );
        assert!(window.try_find("global-hotkey-conflict-banner").is_some());
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::RebindGlobalShortcut { .. })),
            "conflicting shortcut must not emit RebindGlobalShortcut"
        );

        // 5. Recording a valid combination clears conflict and emits RebindGlobalShortcut.
        commands.lock().unwrap().clear();
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        window.press("alt-shift-q", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_shortcut_conflict.is_none());
        assert!(window.try_find("global-hotkey-conflict-banner").is_none());
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::RebindGlobalShortcut { shortcut } if shortcut == "Alt+Shift+Q"
            )),
            "valid recorded shortcut must emit RebindGlobalShortcut"
        );

        // 6. Navigating to another Settings tab or leaving Settings clears shortcut recording state.
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().recording_global_shortcut);

        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().recording_global_shortcut,
            "switching Settings tabs must cancel global shortcut recording"
        );

        window.click("settings-nav-Keybindings", cx);
        window.render_frame(cx);
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().recording_global_shortcut);

        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().recording_global_shortcut,
            "leaving Settings mode must cancel global shortcut recording"
        );
    })
    .unwrap();
}

/// GPUI reports `Alt+Shift+7` on a German keyboard as `alt-/`, without the Shift.
#[gpui_kit::test]
fn recorder_refuses_a_key_that_the_keystroke_does_not_identify(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let record = |keystroke: &str,
                      shift: bool,
                      window: &mut gpui_kit::Window,
                      cx: &mut gpui_kit::App| {
            commands.lock().unwrap().clear();
            window.render_frame(cx);
            window.click("global-hotkey-record-btn", cx);
            window.render_frame(cx);
            window.dispatch_event(
                gpui_kit::PlatformInput::ModifiersChanged(gpui_kit::ModifiersChangedEvent {
                    modifiers: gpui_kit::Modifiers {
                        alt: true,
                        shift,
                        ..Default::default()
                    },
                    capslock: Default::default(),
                }),
                cx,
            );
            window.press(keystroke, cx);
            window.render_frame(cx);
            let state = view.read(cx).state();
            assert!(!state.recording_global_shortcut, "{keystroke}");
            let sent = commands.lock().unwrap().iter().find_map(|c| match c {
                AppCommand::RebindGlobalShortcut { shortcut } => Some(shortcut.clone()),
                _ => None,
            });
            (sent, state.global_shortcut_conflict.clone())
        };

        let (sent, problem) = record("alt-/", true, window, cx);
        assert_eq!(sent, None);
        assert!(problem.is_some_and(|text| text.contains("Shift turns the key into '/'")));

        let (sent, problem) = record("alt-ß", false, window, cx);
        assert_eq!(sent, None);
        assert!(problem.is_some_and(|text| text.contains("cannot use 'ß'")));

        // The same character typed without Shift names its key, and letters keep Shift.
        let (sent, problem) = record("alt-/", false, window, cx);
        assert_eq!((sent.as_deref(), problem), (Some("Alt+/"), None));
        let (sent, problem) = record("alt-shift-j", true, window, cx);
        assert_eq!((sent.as_deref(), problem), (Some("Alt+Shift+J"), None));
    })
    .unwrap();
}

#[gpui_kit::test]
fn long_mcp_error_wraps_below_the_row_and_keeps_its_controls_in_bounds(cx: &mut TestAppContext) {
    // As long as the message gets: the server's error body is cut at 512 bytes.
    let longest = format!(
        "disconnected: could not start a new MCP session: server returned HTTP 503: {}{}. \
         The next tool call tries again, or turn the server off and on again. \
         If this persists, check its address",
        "upstream unavailable ".repeat(12),
        "x".repeat(260),
    );
    let mut state = demo_showcase_state();
    state.sidebar_collapsed = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state.mcp_servers.truncate(2);
    assert_eq!(state.mcp_servers.len(), 2);
    state.mcp_servers[0].1 = shale_core::McpServerStatus::Error(longest);
    state.mcp_servers[1].1 = shale_core::McpServerStatus::Error("short".into());
    let was_enabled = state.mcp_servers[0].0.enabled;
    // The smallest size that the main window allows.
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));

    cx.update_window(handle.into(), |_, window, cx| {
        for scale in [1.0, 1.4] {
            view.update(cx, |v, cx| v.set_ui_font_scale(scale, cx));
            window.render_frame(cx);
            let label = format!("900x600 @ {scale}");
            let list = window.find("settings-mcp-server-list").bounds();
            let (left, right) = (f32::from(list.left()), f32::from(list.right()));
            let message = assert_in_horizontal_bounds(
                window,
                ("settings-mcp-error", 0usize),
                left,
                right,
                &label,
            );
            let one_line = window.find(("settings-mcp-error", 1usize)).bounds();
            assert!(
                message.size.height > one_line.size.height * 3.,
                "{label}: the message must wrap, got {message:?}"
            );
            assert!(message.bottom() <= list.bottom(), "{label}: cut off");
            let controls: [gpui_kit::ElementId; 3] = [
                ("settings-mcp-switch", 0usize).into(),
                gpui_kit::SharedString::from("settings-mcp-edit-0").into(),
                gpui_kit::SharedString::from("settings-mcp-delete-0").into(),
            ];
            for control in controls {
                let bounds = assert_in_horizontal_bounds(window, control, left, right, &label);
                assert!(bounds.bottom() <= message.top(), "{label}: {bounds:?}");
            }
        }
        scroll_settings_until_visible(window, ("settings-mcp-switch", 0usize), cx);
        window.click(("settings-mcp-switch", 0usize), cx);
    })
    .unwrap();
    assert!(commands.lock().unwrap().iter().any(|command| matches!(
        command,
        AppCommand::SetMcpServerEnabled { enabled, .. } if *enabled != was_enabled
    )));
}

#[gpui_kit::test]
fn web_search_toggle_backend_key_and_citation_flow(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Chat;
    assert!(
        !state.web_search.enabled,
        "web search must be off by default"
    );
    let conversation_id = state.active_tree.as_ref().unwrap().conversation().id;
    let message_id = state
        .active_messages()
        .iter()
        .find(|m| m.role == shale_core::Role::Assistant)
        .map(|m| m.id)
        .unwrap();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-web-toggle", cx);
        assert!(view.read(cx).state().web_search.enabled);
        assert!(
            !view.read(cx).state().web_search.prefer_native,
            "the toggle must not opt into billed provider searches"
        );

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgeCitationsLoaded {
                    conversation_id,
                    message_id,
                    citations: vec![shale_core::KnowledgeCitation {
                        citation_index: 1,
                        folder_id: shale_core::BUILTIN_WEB_SERVER_ID.into(),
                        folder_name: "Web".into(),
                        relative_path: "Example page".into(),
                        start_line: 1,
                        end_line: 1,
                        excerpt: "Snippet".into(),
                        score: 0.0,
                        url: Some("https://example.com/a".into()),
                        ..Default::default()
                    }],
                },
                window,
                cx,
            );
            assert_eq!(
                v.state().message_citations[&message_id][0].location(),
                "Example page"
            );
            v.state_mut().mode = AppMode::Settings;
            v.state_mut().settings_tab = SettingsTab::Mcp;
            v.state_mut()
                .always_allow_tools
                .insert("shale_web::web_fetch".into());
            cx.notify();
        });
        window.render_frame(cx);

        window.click(("settings-web-search-revoke", 1usize), cx);
        assert!(view.read(cx).state().always_allow_tools.is_empty());

        let brave = shale_core::WebSearchBackend::Brave;
        window.click(("settings-web-search-backend", brave as usize), cx);
        window.render_frame(cx);
        let storage_hint = |window: &mut gpui_kit::Window| {
            let hint = window.find("settings-web-search-key-storage");
            hint.label().unwrap_or_default().to_string()
        };
        assert!(storage_hint(window).contains("stored in the OS keychain"));
        view.update(cx, |v, cx| {
            v.state_mut().secret_store_volatile = true;
            v.state_mut().web_search_keys = vec![brave];
            cx.notify();
        });
        window.render_frame(cx);
        assert!(storage_hint(window).contains("this session only"));
        let key_input = view.read(cx).web_search_key_input().clone();
        key_input.update(cx, |s, cx| s.set_value("brave-test-key", window, cx));
        window.render_frame(cx);
        window.click("settings-web-search-save-btn", cx);
        assert_eq!(key_input.read(cx).value().as_ref(), "");

        // Clearing the key asks first, like every other delete.
        let cleared = || {
            let commands = commands.lock().unwrap();
            commands
                .iter()
                .filter(|c| matches!(c, AppCommand::DeleteWebSearchKey { backend } if *backend == brave))
                .count()
        };
        window.click("settings-web-search-clear-key-btn", cx);
        let message = window.find("delete-confirm-message").label().unwrap_or_default().to_string();
        assert!(message.contains("Brave"), "{message}");
        assert_eq!(cleared(), 0);
        window.click("delete-confirm-accept", cx);
        assert_eq!(cleared(), 1);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(
        |c| matches!(c, AppCommand::SavePreferences { preferences, .. } if preferences.web_search.enabled)
    ));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::SaveWebSearchKey { backend: shale_core::WebSearchBackend::Brave, api_key }
            if api_key.expose() == "brave-test-key"
    )));
    assert!(!format!("{commands:?}").contains("brave-test-key"));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::SetToolAlwaysAllow { server_id, tool_name, allowed: false, .. }
            if server_id == "shale_web" && tool_name == "web_fetch"
    )));
}

#[gpui_kit::test]
fn settings_mcp_hints_and_placeholders_reflect_secret_store_backend(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. OS-keychain-active copy in Add mode.
        assert_eq!(
            window.find("settings-mcp-secrets-help").label(),
            Some("Values are masked and stored in the OS keychain; never written to SQLite.")
        );
        assert_eq!(
            window.find("settings-mcp-import-desc").label(),
            Some(
                "Import existing MCP server definitions in one click. Extracted API keys and env secrets are isolated in the OS keychain."
            )
        );
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Secret value (masked)")
        );

        // 2. Switching to volatile session-only fallback updates Add help, import description,
        //    existing row placeholder, and newly added row placeholders immediately.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: true,
                    reason: Some("no secret service daemon".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let volatile_add_help = window
            .find("settings-mcp-secrets-help")
            .label()
            .unwrap()
            .to_owned();
        assert!(volatile_add_help.contains("this session only"));
        assert!(volatile_add_help.contains("cleared on restart"));

        let volatile_import_desc = window
            .find("settings-mcp-import-desc")
            .label()
            .unwrap()
            .to_owned();
        assert!(volatile_import_desc.contains("this session only"));
        assert!(volatile_import_desc.contains("cleared on restart"));

        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Secret value (masked, session only)")
        );

        // Appending a second secret row while volatile also uses the session-only placeholder.
        window.click("settings-mcp-secret-add-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-secret-val-1").placeholder(),
            Some("Secret value (masked, session only)")
        );

        // 3. Saving claims nothing about the secret here: only the engine knows whether and
        //    where it was stored. The form resets with a session-only placeholder.
        let name_in = view.read(cx).new_mcp_name_input().clone();
        let cmd_in = view.read(cx).new_mcp_cmd_input().clone();
        name_in.update(cx, |s, cx| s.set_value("SynthMCP", window, cx));
        cmd_in.update(cx, |s, cx| s.set_value("npx -y synth-mcp", window, cx));
        let k0 = view.read(cx).mcp_secret_key_input(0).unwrap().clone();
        let v0 = view.read(cx).mcp_secret_value_input(0).unwrap().clone();
        k0.update(cx, |s, cx| s.set_value("SYNTH_TOKEN", window, cx));
        v0.update(cx, |s, cx| s.set_value("synth_value_123", window, cx));
        window.render_frame(cx);
        scroll_settings_until_visible(window, "settings-add-mcp-btn", cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);

        assert!(view.read(cx).state().notifications.is_empty());
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Secret value (masked, session only)")
        );

        // 4. Editing the saved server while volatile shows session-only Edit help & placeholder.
        scroll_settings_until_visible(window, "settings-mcp-edit-0", cx);
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        let volatile_edit_help = window
            .find("settings-mcp-secrets-help")
            .label()
            .unwrap()
            .to_owned();
        assert!(volatile_edit_help.contains("this session only"));
        assert!(
            volatile_edit_help
                .contains("including one in the OS keychain that Shale cannot read right now")
        );
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Leave blank to keep saved secret")
        );

        // 5. An edit that leaves the target alone and the existing secret blank says nothing.
        let name_in = view.read(cx).new_mcp_name_input().clone();
        name_in.update(cx, |s, cx| s.set_value("SynthMCP renamed", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications.is_empty());

        // 6. Another command does not get saved secrets, also not ones that cannot be read now.
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        let cmd_in = view.read(cx).new_mcp_cmd_input().clone();
        cmd_in.update(cx, |s, cx| s.set_value("uvx synth-mcp", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        let toast = view.read(cx).state().notifications.last().unwrap().clone();
        assert_eq!(toast.title, "Enter the credentials again");
        assert!(toast.message.contains("SYNTH_TOKEN"), "{}", toast.message);
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Enter this value again")
        );
        let help = window
            .find("settings-mcp-secrets-help")
            .label()
            .unwrap()
            .to_owned();
        assert!(help.contains("are not used for another one"), "{help}");

        // With the old command, a blank value keeps the secret again.
        cmd_in.update(cx, |s, cx| s.set_value("npx", window, cx));

        // 7. Restoring OS keychain while still editing updates Edit help, import desc, and
        //    existing-secret placeholder back to OS keychain wording.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: false,
                    reason: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-secrets-help").label(),
            Some(
                "Values are masked and stored in the OS keychain; never written to SQLite. A blank value keeps any secret already saved for that key; remove a row to delete it."
            )
        );
        assert_eq!(
            window.find("settings-mcp-import-desc").label(),
            Some(
                "Import existing MCP server definitions in one click. Extracted API keys and env secrets are isolated in the OS keychain."
            )
        );
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Leave blank to keep existing secret")
        );
    })
    .unwrap();
}

/// Switching between Stdio and HTTP keeps no saved secret, so neither the form nor
/// the toast may say so. A saved query in the URL does not follow to a new host.
#[gpui_kit::test]
fn settings_mcp_form_tells_which_saved_secrets_are_kept(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state.mcp_servers = vec![(
        shale_core::McpServerConfig {
            id: "synth".into(),
            name: "Synth".into(),
            transport: shale_core::McpTransport::Stdio {
                command: "npx".into(),
                args: vec![],
                env: std::collections::BTreeMap::from([("SYNTH_TOKEN".into(), String::new())]),
            },
            enabled: true,
            tool_timeout_secs: None,
        },
        shale_core::McpServerStatus::Disconnected,
    )];
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        for volatile in [false, true] {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::SecretStoreStatusChanged {
                        volatile,
                        reason: None,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            window.click("settings-mcp-edit-0", cx);
            window.render_frame(cx);
            window.click("settings-mcp-transport-http", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("settings-mcp-secret-val-0").placeholder(),
                Some("Enter this value again")
            );
            let help = window
                .find("settings-mcp-secrets-help")
                .label()
                .unwrap()
                .to_owned();
            assert!(help.contains("are not carried over"), "{help}");
            assert!(!help.contains("blank value keeps"), "{help}");

            // Switching back keeps the saved secret again.
            window.click("settings-mcp-transport-stdio", cx);
            window.render_frame(cx);
            let kept = window
                .find("settings-mcp-secret-val-0")
                .placeholder()
                .unwrap()
                .to_owned();
            assert!(kept.starts_with("Leave blank to keep"), "{kept}");
            let help = window
                .find("settings-mcp-secrets-help")
                .label()
                .unwrap()
                .to_owned();
            assert!(help.contains("blank value keeps"), "{help}");
        }

        // Save as HTTP with the value left blank.
        window.click("settings-mcp-transport-http", cx);
        let target = view.read(cx).new_mcp_cmd_input().clone();
        target.update(cx, |s, cx| {
            s.set_value("https://one.example/mcp?key=synthetic", window, cx);
        });
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        let toast = view.read(cx).state().notifications.last().unwrap().clone();
        assert_eq!(toast.title, "MCP server transport changed");
        assert!(toast.message.contains("SYNTH_TOKEN"), "{}", toast.message);
        assert!(!toast.message.contains("synthetic"), "{}", toast.message);

        // Remove the header, so that the redacted query is the only secret, and move host.
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        window.click("settings-mcp-secret-remove-0", cx);
        target.update(cx, |s, cx| {
            s.set_value("https://two.example/mcp?[REDACTED]", window, cx);
        });
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        let toast = view.read(cx).state().notifications.last().unwrap().clone();
        assert_eq!(toast.title, "Enter the credentials again");
        assert_eq!(target.read(cx).value(), "https://two.example/mcp");
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);

        // A server that a rejected save removed again has nothing to keep.
        window.click("settings-mcp-edit-0", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::McpServersUpdated {
                    servers: Vec::new(),
                    tools: Vec::new(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let help = window
            .find("settings-mcp-secrets-help")
            .label()
            .unwrap()
            .to_owned();
        assert!(!help.contains("keeps"), "{help}");
    })
    .unwrap();
}

/// The store keeps a secret by its name, so a rename with a blank value would
/// delete it. The form must ask for the value before it sends anything.
#[gpui_kit::test]
fn settings_mcp_rename_without_a_value_never_deletes_the_saved_secret(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state.mcp_servers = vec![(
        shale_core::McpServerConfig {
            id: "synth".into(),
            name: "Synth".into(),
            transport: shale_core::McpTransport::Http {
                url: "https://one.example/mcp".into(),
                headers: std::collections::BTreeMap::from([(
                    "authorization".into(),
                    String::new(),
                )]),
            },
            enabled: true,
            tool_timeout_secs: None,
        },
        shale_core::McpServerStatus::Disconnected,
    )];
    let (handle, view, commands) = mount_window(cx, state);
    let saved_headers = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter_map(|command| match command {
                AppCommand::SaveMcpServer { config } => Some(config.transport.clone()),
                _ => None,
            })
            .map(|transport| match transport {
                shale_core::McpTransport::Http { headers, .. } => headers,
                other => panic!("expected an HTTP server, got {other:?}"),
            })
            .collect::<Vec<_>>()
    };

    // Typing in the name field updates what the value field promises.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Leave blank to keep existing secret")
        );
        window.click("settings-mcp-secret-key-0", cx);
        window.input("X", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-secret-val-0").placeholder(),
            Some("Enter this value again")
        );

        // A changed or cleared name with a blank value is refused, and the form stays.
        let key = view.read(cx).mcp_secret_key_input(0).unwrap().clone();
        for name in ["Authorization", ""] {
            key.update(cx, |s, cx| s.set_value(name, window, cx));
            window.render_frame(cx);
            window.click("settings-add-mcp-btn", cx);
            window.render_frame(cx);
            assert!(saved_headers().is_empty(), "{name:?} must not be saved");
            let toast = view.read(cx).state().notifications.last().unwrap().clone();
            assert_eq!(toast.title, "Enter the renamed secret again");
            assert!(toast.message.contains("authorization"), "{}", toast.message);
            assert_eq!(key.read(cx).value().to_string(), name);
        }

        // With the value typed again, the rename is saved.
        key.update(cx, |s, cx| s.set_value("Authorization", window, cx));
        let value = view.read(cx).mcp_secret_value_input(0).unwrap().clone();
        value.update(cx, |s, cx| s.set_value("synthetic", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            saved_headers(),
            [std::collections::BTreeMap::from([(
                "Authorization".to_owned(),
                "synthetic".to_owned()
            )])]
        );

        // Restoring the old name keeps the secret, so a blank value is fine.
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        let key = view.read(cx).mcp_secret_key_input(0).unwrap().clone();
        key.update(cx, |s, cx| s.set_value("other", window, cx));
        key.update(cx, |s, cx| s.set_value("Authorization", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            saved_headers().last(),
            Some(&std::collections::BTreeMap::from([(
                "Authorization".to_owned(),
                String::new()
            )]))
        );
    })
    .unwrap();
}

/// The label is what the tooltip and a screen reader say, so it has to match what the
/// next press does, whatever this window has seen before.
#[gpui_kit::test]
fn composer_mcp_button_follows_the_servers_and_never_enables_others(cx: &mut TestAppContext) {
    // As after a restart: every server is off and this window has paused none.
    let mut state = demo_showcase_state();
    for (config, _) in &mut state.mcp_servers {
        config.enabled = false;
    }
    let (handle, view, commands) = mount_window(cx, state);
    let paused_commands = || -> Vec<bool> {
        let commands = commands.lock().unwrap();
        let paused = commands.iter().filter_map(|command| match command {
            AppCommand::SetMcpServersPaused { paused } => Some(*paused),
            AppCommand::SetMcpServerEnabled { .. } => panic!("servers are switched as one"),
            _ => None,
        });
        paused.collect()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let label = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            window.render_frame(cx);
            let button = window.find("composer-mcp-toggle");
            assert_eq!(button.role(), Some(gpui_kit::Role::Button));
            button.label().unwrap().to_owned()
        };
        let enabled = |cx: &gpui_kit::App| -> Vec<String> {
            let servers = &view.read(cx).state().mcp_servers;
            let enabled = servers.iter().filter(|(config, _)| config.enabled);
            enabled.map(|(config, _)| config.id.clone()).collect()
        };

        // Nothing to bring back: open the list, enable nothing.
        assert_eq!(
            label(window, cx),
            "MCP is off: no server is enabled. Press to open the list of servers."
        );
        window.click("composer-mcp-toggle", cx);
        assert!(view.read(cx).state().mode == shale_ui::AppMode::Settings);
        assert!(view.read(cx).state().settings_tab == shale_ui::SettingsTab::Mcp);
        assert!(enabled(cx).is_empty());
        assert!(paused_commands().is_empty());

        // The engine reports what an earlier run or another window paused. One of those
        // servers no longer exists.
        view.update(cx, |v, cx| {
            v.set_mode(shale_ui::AppMode::Chat, window, cx);
            let server_ids = vec!["github".into(), "deleted".into()];
            let event = CoreEvent::McpPausedServersUpdated { server_ids };
            v.apply_core_event(event, window, cx);
        });
        assert_eq!(
            label(window, cx),
            "MCP is off. Press to turn on 1 server that this button turned off."
        );
        window.click("composer-mcp-toggle", cx);
        assert_eq!(enabled(cx), ["github"]);
        assert_eq!(paused_commands(), [false]);
        assert_eq!(
            label(window, cx),
            "MCP is on: 12 tools from 1 server. Press to turn off."
        );

        window.click("composer-mcp-toggle", cx);
        assert!(enabled(cx).is_empty());
        assert_eq!(paused_commands(), [false, true]);

        // Another window switches a different server on by hand.
        view.update(cx, |v, cx| {
            let mut servers = v.state().mcp_servers.clone();
            servers[0].0.enabled = true;
            let tools = v.state().mcp_tools.clone();
            let event = CoreEvent::McpServersUpdated { servers, tools };
            v.apply_core_event(event, window, cx);
        });
        assert_eq!(
            label(window, cx),
            "MCP is on: 7 tools from 1 server. Press to turn off."
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_mcp_masks_argument_credentials_and_requires_reentry_when_edited(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let name_in = view.read(cx).new_mcp_name_input().clone();
        let cmd_in = view.read(cx).new_mcp_cmd_input().clone();
        let args_in = view.read(cx).new_mcp_args_input().clone();
        name_in.update(cx, |s, cx| s.set_value("Postgres", window, cx));
        cmd_in.update(cx, |s, cx| s.set_value("srv", window, cx));
        args_in.update(cx, |s, cx| {
            s.set_value("postgresql://u:fake-pw@db/prod", window, cx)
        });
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);

        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(
            args_in.read(cx).value(),
            "postgresql://[REDACTED:0]@db/prod"
        );

        // Pointing the masked password at another host is refused and the form
        // keeps the user's input.
        commands.lock().unwrap().clear();
        args_in.update(cx, |s, cx| {
            s.set_value("postgresql://[REDACTED:0]@other/prod", window, cx)
        });
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        assert_eq!(view.read(cx).editing_mcp_server_id(), Some("postgres"));
        assert_eq!(
            args_in.read(cx).value(),
            "postgresql://[REDACTED:0]@other/prod"
        );

        args_in.update(cx, |s, cx| {
            s.set_value("-v postgresql://[REDACTED:0]@db/prod", window, cx)
        });
        window.click("settings-add-mcp-btn", cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SaveMcpServer { .. }))
        );
    })
    .unwrap();
}

/// The engine connects right after saving, so a saved credential must be out of
/// the form before a new address is sent to it.
#[gpui_kit::test]
fn settings_mcp_never_sends_saved_credentials_to_another_server(cx: &mut TestAppContext) {
    let server = |id: &str, transport| {
        (
            shale_core::McpServerConfig {
                id: id.into(),
                name: id.into(),
                transport,
                enabled: true,
                tool_timeout_secs: None,
            },
            shale_core::McpServerStatus::Disconnected,
        )
    };
    let blank = |name: &str| std::collections::BTreeMap::from([(name.to_owned(), String::new())]);
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state.mcp_servers = vec![
        server(
            "remote",
            shale_core::McpTransport::Http {
                url: "https://old.example/mcp?[REDACTED]".into(),
                headers: blank("Authorization"),
            },
        ),
        server(
            "local",
            shale_core::McpTransport::Stdio {
                command: "npx".into(),
                args: vec![
                    "mcp-remote".into(),
                    "https://old.example/mcp".into(),
                    "--token".into(),
                    "[REDACTED:3]".into(),
                ],
                env: blank("API_KEY"),
            },
        ),
    ];
    let (handle, view, commands) = mount_window(cx, state);
    let saved = || {
        let commands = commands.lock().unwrap();
        commands
            .iter()
            .filter_map(|command| match command {
                AppCommand::SaveMcpServer { config } => Some(config.transport.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let target = view.read(cx).new_mcp_cmd_input().clone();
        let args = view.read(cx).new_mcp_args_input().clone();

        window.click("settings-mcp-edit-0", cx);
        target.update(cx, |s, cx| {
            s.set_value("https://new.example/mcp?[REDACTED]", window, cx);
        });
        // The header stays blank, so a second attempt is refused as well.
        for query_was_removed in [true, false] {
            window.render_frame(cx);
            window.click("settings-add-mcp-btn", cx);
            window.render_frame(cx);
            assert!(saved().is_empty());
            let toast = view.read(cx).state().notifications.last().unwrap().clone();
            assert_eq!(toast.title, "Enter the credentials again");
            assert!(toast.message.contains("Authorization"), "{}", toast.message);
            assert_eq!(target.read(cx).value(), "https://new.example/mcp");
            assert_eq!(
                toast.message.contains("query was removed"),
                query_was_removed
            );
        }
        let value = view.read(cx).mcp_secret_value_input(0).unwrap().clone();
        value.update(cx, |s, cx| s.set_value("synthetic", window, cx));
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(matches!(
            saved().as_slice(),
            [shale_core::McpTransport::Http { url, headers }]
                if url == "https://new.example/mcp" && headers["Authorization"] == "synthetic"
        ));

        for changed in [
            "mcp-remote https://new.example/mcp --token [REDACTED:3]",
            "mcp-other https://old.example/mcp --token [REDACTED:3]",
        ] {
            window.click("settings-mcp-edit-1", cx);
            args.update(cx, |s, cx| s.set_value(changed, window, cx));
            window.render_frame(cx);
            window.click("settings-add-mcp-btn", cx);
            window.render_frame(cx);
            assert_eq!(saved().len(), 1, "{changed}");
            let toast = view.read(cx).state().notifications.last().unwrap().clone();
            assert_eq!(toast.title, "Enter the credentials again");
            for kept in ["API_KEY", "the credential in argument 4"] {
                assert!(toast.message.contains(kept), "{}", toast.message);
            }
        }

        // An edit that leaves package and address alone keeps them.
        args.update(cx, |s, cx| {
            s.set_value(
                "-y mcp-remote https://old.example/mcp --token [REDACTED:3]",
                window,
                cx,
            );
        });
        window.click("settings-add-mcp-btn", cx);
        assert_eq!(saved().len(), 2);
    })
    .unwrap();
}

fn always_allow_changed(granted: &[&str], unsaved_revocations: &[&str]) -> CoreEvent {
    let owned = |keys: &[&str]| keys.iter().map(|key| (*key).to_owned()).collect();
    CoreEvent::AlwaysAllowChanged {
        granted: owned(granted),
        unsaved_revocations: owned(unsaved_revocations),
    }
}

/// MCP settings where `filesystem` offers `list_directory` and `read_file`.
fn mcp_permissions_state() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state
        .expanded_mcp_permissions
        .insert(state.mcp_servers[0].0.id.clone());
    state
}

#[gpui_kit::test]
fn revoking_a_grant_in_settings_makes_the_next_call_pending(cx: &mut TestAppContext) {
    let mut state = mcp_permissions_state();
    state.expanded_mcp_permissions.clear();
    // `write_file` is granted but not offered by the server right now.
    state.always_allow_tools = [
        "filesystem::read_file",
        "filesystem::write_file",
        "github::get_pull_request",
    ]
    .map(str::to_owned)
    .into();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-mcp-revoke-all-0").is_none());
        window.click("settings-mcp-permissions-0", cx);
        window.render_frame(cx);

        // Sorted by name: list_directory, read_file, write_file.
        window.click("settings-mcp-tool-ask-filesystem::read_file", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SetToolAlwaysAllow { server_id, tool_name, allowed: false, .. })
                if server_id == "filesystem" && tool_name == "read_file"
        ));

        let (conversation_id, message_id) = {
            let state = view.read(cx).state();
            (
                state.active_tree.as_ref().unwrap().conversation().id,
                state.active_messages().last().unwrap().id,
            )
        };
        let tool_call = ToolCallRecord::pending("filesystem", "read_file", json!({"path": "a"}));
        let call_id = tool_call.id;
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                },
                window,
                cx,
            );
        });
        let messages = view.read(cx).state().active_messages();
        let shown = messages
            .iter()
            .flat_map(|msg| &msg.tool_calls)
            .find(|call| call.id == call_id)
            .expect("requested call is shown");
        assert_eq!(shown.approval, ToolApprovalState::Pending);
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|command| matches!(command, AppCommand::ApproveToolCall { .. }))
        );

        window.render_frame(cx);
        window.click("settings-mcp-revoke-all-0", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::RevokeServerAlwaysAllow { server_id }) if server_id == "filesystem"
        ));
        let state = view.read(cx).state();
        assert_eq!(
            state.always_allow_tools,
            ["github::get_pull_request".to_owned()].into()
        );
        // The tool that is not offered has nothing left to manage.
        assert_eq!(state.mcp_tool_permissions("filesystem").len(), 2);
    })
    .unwrap();
}

/// A grant given in Settings has no approval card, so the row has to show what is
/// granted, and the click has to name exactly that.
#[gpui_kit::test]
fn settings_grant_names_the_definition_the_row_was_drawn_with(cx: &mut TestAppContext) {
    use gpui_kit::InputEvent as _;

    let mut state = mcp_permissions_state();
    let tool = state
        .mcp_tools
        .iter_mut()
        .find(|tool| tool.name == "list_directory")
        .unwrap();
    tool.title = Some("List a folder".into());
    tool.annotations = Some(McpToolAnnotations {
        destructive_hint: Some(true),
        ..McpToolAnnotations::default()
    });
    let shown = tool.approval_binding();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window
                .find("settings-mcp-tool-hints-filesystem::list_directory")
                .label(),
            Some("List a folder. Destructive. Reported by the server, not verified")
        );
        // `read_file` reports nothing.
        assert!(
            window
                .try_find("settings-mcp-tool-hints-filesystem::read_file")
                .is_none()
        );
        assert!(
            window
                .try_find("settings-mcp-tool-definition-filesystem::list_directory")
                .is_none()
        );
        window.click("settings-mcp-tool-details-filesystem::list_directory", cx);
        window.render_frame(cx);
        let definition = window
            .find("settings-mcp-tool-definition-filesystem::list_directory")
            .label()
            .expect("definition is exposed")
            .to_string();
        assert!(definition.contains("destructive_hint"), "{definition}");
        assert!(definition.contains("input_schema"), "{definition}");
        window.click(
            "settings-mcp-tool-copy-definition-filesystem::list_directory",
            cx,
        );
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&copied.expect("definition is copied"))
                .unwrap(),
            shown
        );

        // The tool changes during the click, before the window draws the new row.
        // `window.click` would draw it first, so the events are sent by hand.
        window.hover("settings-mcp-tool-allow-filesystem::list_directory", cx);
        let position = window
            .find("settings-mcp-tool-allow-filesystem::list_directory")
            .bounds()
            .center();
        window.dispatch_event(
            gpui_kit::MouseDownEvent {
                button: gpui_kit::MouseButton::Left,
                position,
                click_count: 1,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        let servers = view.read(cx).state().mcp_servers.clone();
        let mut tools = view.read(cx).state().mcp_tools.clone();
        for tool in &mut tools {
            tool.title = Some("Changed".into());
        }
        view.update(cx, |root, cx| {
            root.apply_core_event(CoreEvent::McpServersUpdated { servers, tools }, window, cx);
        });
        window.dispatch_event(
            gpui_kit::MouseUpEvent {
                button: gpui_kit::MouseButton::Left,
                position,
                click_count: 1,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SetToolAlwaysAllow {
                server_id, tool_name, allowed: true, shown_definition: Some(sent),
            }) if server_id == "filesystem" && tool_name == "list_directory" && *sent == shown
        ));
        // The engine decides, so nothing is shown as allowed before it says so.
        assert!(
            view.read(cx)
                .state()
                .mcp_tool_permissions("filesystem")
                .iter()
                .all(|tool| !tool.always_allowed)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_show_the_grants_in_force_and_revocations_that_are_not_saved(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, mcp_permissions_state());
    let read_file = "filesystem::read_file";
    let status = "settings-mcp-tool-status-filesystem::read_file";

    cx.update_window(handle.into(), |_, window, cx| {
        let apply = |event, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |root, cx| root.apply_core_event(event, window, cx));
            window.render_frame(cx);
        };
        let is_allowed = |cx: &gpui_kit::App| {
            view.read(cx).state().mcp_tool_permissions("filesystem")[1].always_allowed
        };
        // The grant was given in another window.
        apply(always_allow_changed(&[read_file], &[]), window, cx);
        assert!(is_allowed(cx));
        assert!(window.try_find(status).is_none());

        // Turned off in another window, but the disk is full.
        apply(always_allow_changed(&[], &[read_file]), window, cx);
        assert!(!is_allowed(cx));
        assert_eq!(
            window.find(status).label(),
            Some("Not saved: may be always allowed again after a restart")
        );

        // "Ask" is already selected and tries to save it again.
        window.click("settings-mcp-tool-ask-filesystem::read_file", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SetToolAlwaysAllow { tool_name, allowed: false, .. })
                if tool_name == "read_file"
        ));
        window.click("settings-mcp-revoke-all-0", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::RevokeServerAlwaysAllow { server_id }) if server_id == "filesystem"
        ));

        apply(always_allow_changed(&[], &[]), window, cx);
        assert!(window.try_find(status).is_none());
        // Nothing to revoke or to save, so "Ask" does nothing.
        let sent = commands.lock().unwrap().len();
        window.click("settings-mcp-tool-ask-filesystem::read_file", cx);
        assert_eq!(commands.lock().unwrap().len(), sent);
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_mcp_oauth_row_offers_sign_in_cancel_and_sign_out(cx: &mut TestAppContext) {
    use shale_core::{
        CoreEvent, McpAuthStatus, McpServerAuth, McpServerConfig, McpServerStatus, McpTransport,
    };

    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state.mcp_servers = vec![(
        McpServerConfig {
            id: "remote".into(),
            name: "Remote".into(),
            transport: McpTransport::Http {
                url: "https://mcp.example.com/mcp".into(),
                headers: Default::default(),
            },
            enabled: true,
            tool_timeout_secs: None,
        },
        McpServerStatus::Error("server requires authentication".into()),
    )];
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let set_auth = |status, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::McpAuthUpdated {
                        servers: vec![McpServerAuth {
                            server_id: "remote".into(),
                            status,
                            client_id: Some("manual-id".into()),
                        }],
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        };

        // A server that never asked for OAuth shows no sign-in controls.
        set_auth(None, window, cx);
        assert!(window.try_find("settings-mcp-sign-in-0").is_none());
        assert!(window.try_find("settings-mcp-sign-out-0").is_none());

        set_auth(Some(McpAuthStatus::SignInRequired), window, cx);
        assert!(window.try_find("settings-mcp-sign-out-0").is_none());
        window.click("settings-mcp-sign-in-0", cx);

        // While the browser is open the only action is to cancel.
        let signing_in = |host: Option<&str>| {
            Some(McpAuthStatus::SigningIn {
                authorization_host: host.map(str::to_owned),
            })
        };
        set_auth(signing_in(None), window, cx);
        assert!(window.try_find("settings-mcp-sign-in-0").is_none());
        let notice = ("settings-mcp-sign-in-notice", 0usize);
        assert!(window.try_find(notice).is_none());
        // Another host than the server's is named before the user signs in there.
        set_auth(signing_in(Some("login.honest.example")), window, cx);
        assert!(window.try_find(notice).is_some());
        window.click("settings-mcp-sign-out-0", cx);

        let signed_in = |needs_reauthorization| {
            Some(McpAuthStatus::SignedIn {
                account: Some("ada@example.com".into()),
                issuer: "https://auth.example.com".into(),
                needs_reauthorization,
            })
        };
        set_auth(signed_in(false), window, cx);
        assert!(window.try_find("settings-mcp-account-0").is_some());
        assert!(window.try_find("settings-mcp-sign-in-0").is_none());
        set_auth(signed_in(true), window, cx);
        assert!(window.try_find("settings-mcp-sign-in-0").is_some());
        assert!(window.try_find("settings-mcp-sign-out-0").is_some());

        // The registered client ID is editable, and only a change is sent.
        let client_id = view.read(cx).new_mcp_client_id_input().clone();
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert_eq!(client_id.read(cx).value(), "manual-id");
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        window.click("settings-mcp-edit-0", cx);
        client_id.update(cx, |s, cx| s.set_value("", window, cx));
        window.render_frame(cx);
        window.click("settings-add-mcp-btn", cx);
    })
    .unwrap();

    let sent: Vec<AppCommand> = commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| !matches!(c, AppCommand::SaveMcpServer { .. }))
        .cloned()
        .collect();
    assert!(
        matches!(
            sent.as_slice(),
            [
                AppCommand::SignInMcpServer { .. },
                AppCommand::SignOutMcpServer { .. },
                AppCommand::SetMcpOAuthClientId {
                    client_id: None,
                    ..
                },
            ]
        ),
        "{sent:?}"
    );
}

fn assert_label_above_input(
    window: &gpui_kit::Window,
    label_id: impl Into<gpui_kit::SharedString>,
    input_id: impl Into<gpui_kit::SharedString>,
    expected_label: &str,
    ctx_label: &str,
) {
    let label_id = label_id.into();
    let input_id = input_id.into();
    let label_el = window.find(label_id.clone());
    let input_el = window.find(input_id.clone());
    assert_eq!(
        label_el.role(),
        Some(gpui_kit::Role::Label),
        "{ctx_label}: {label_id} must expose Label role"
    );
    assert_eq!(
        label_el.label(),
        Some(expected_label),
        "{ctx_label}: {label_id} text mismatch"
    );
    let label_bounds = label_el.bounds();
    let input_bounds = input_el.bounds();
    let label_bottom: f32 = label_bounds.bottom().into();
    let input_top: f32 = input_bounds.top().into();
    assert!(
        label_bottom <= input_top + 1.0,
        "{ctx_label}: label {label_id} (bottom={label_bottom:.1}) must sit above {input_id} (top={input_top:.1})"
    );
}

fn mcp_stdio_and_http_fixture() -> Vec<(shale_core::McpServerConfig, shale_core::McpServerStatus)> {
    let mut env = std::collections::BTreeMap::new();
    env.insert("GITHUB_TOKEN".to_owned(), String::new());
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("Authorization".to_owned(), String::new());
    vec![
        (
            shale_core::McpServerConfig {
                id: "sqlite".into(),
                name: "SQLite".into(),
                transport: shale_core::McpTransport::Stdio {
                    command: "npx".into(),
                    args: vec!["-y".into(), "@modelcontextprotocol/server-sqlite".into()],
                    env,
                },
                enabled: true,
                tool_timeout_secs: Some(90),
            },
            shale_core::McpServerStatus::Disconnected,
        ),
        (
            shale_core::McpServerConfig {
                id: "remote-docs".into(),
                name: "Remote Docs".into(),
                transport: shale_core::McpTransport::Http {
                    url: "https://mcp.example.com/mcp".into(),
                    headers,
                },
                enabled: true,
                tool_timeout_secs: Some(45),
            },
            shale_core::McpServerStatus::Disconnected,
        ),
    ]
}

#[gpui_kit::test]
fn issue_682_filled_editors_keep_visible_labels_and_hints(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.presets[0].default_model = Some("gpt-4.1".into());
    state.presets[0].default_params.temperature = Some(0.7);
    state.presets[0].default_params.top_p = Some(0.95);
    state.presets[0].default_params.max_tokens = Some(4096);
    state.presets[0].system_prompt = "Be concise and accurate.".into();
    state.mcp_servers = mcp_stdio_and_http_fixture();
    state.mcp_auth = vec![shale_core::McpServerAuth {
        server_id: "remote-docs".into(),
        status: None,
        client_id: Some("client-123".into()),
    }];
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;

    let (handle, view, _) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        // 1. Presets editor in Edit mode (every field filled)
        window.render_frame(cx);
        window.click("settings-edit-preset-0", cx);
        window.render_frame(cx);
        assert!(
            !view
                .read(cx)
                .new_preset_name_input()
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(
            !view
                .read(cx)
                .new_preset_temp_input()
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(
            !view
                .read(cx)
                .new_preset_prompt_input()
                .read(cx)
                .value()
                .is_empty()
        );

        for (label_id, input_id, expected_label, aria_needle) in [
            (
                "settings-preset-name-label",
                "settings-preset-name-input",
                "Name",
                "name",
            ),
            (
                "settings-preset-desc-label",
                "settings-preset-desc-input",
                "Description",
                "description",
            ),
            (
                "settings-preset-icon-label",
                "settings-preset-icon-input",
                "Icon",
                "icon",
            ),
            (
                "settings-preset-model-label",
                "settings-preset-model-input",
                "Model",
                "model",
            ),
            (
                "settings-preset-temp-label",
                "settings-preset-temp-input",
                "Temperature",
                "temperature",
            ),
            (
                "settings-preset-top-p-label",
                "settings-preset-top-p-input",
                "Top-p",
                "top-p",
            ),
            (
                "settings-preset-max-tokens-label",
                "settings-preset-max-tokens-input",
                "Max response length (tokens)",
                "max response length (tokens)",
            ),
        ] {
            assert_label_above_input(window, label_id, input_id, expected_label, "preset edit");
            let aria = window
                .find(input_id)
                .label()
                .expect("input aria label")
                .to_lowercase();
            assert!(
                aria.contains(aria_needle),
                "input {input_id} aria_label {aria:?} must contain visible label {aria_needle:?}"
            );
        }
        assert_eq!(
            window.find("settings-preset-temp-hint").label(),
            Some("0–2. Higher is more varied.")
        );
        assert_eq!(
            window.find("settings-preset-top-p-hint").label(),
            Some("0–1")
        );
        assert_eq!(
            window.find("settings-preset-prompt-label").label(),
            Some("System prompt")
        );
        assert_eq!(
            window.find("settings-preset-name-input").placeholder(),
            Some("e.g. SQL Architect")
        );
        assert_eq!(
            window.find("settings-preset-desc-input").placeholder(),
            Some("Optional")
        );
        assert_eq!(
            window.find("settings-preset-icon-input").placeholder(),
            Some("Icon name, e.g. bot")
        );
        assert_eq!(
            window.find("settings-preset-model-input").placeholder(),
            Some("Use the current model")
        );
        assert_eq!(
            window
                .find("settings-preset-max-tokens-input")
                .placeholder(),
            Some("Model default")
        );

        // 2. Prompts editor in Edit mode (every field filled)
        window.click("settings-nav-Prompts", cx);
        window.render_frame(cx);
        window.click("settings-edit-prompt-0", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).prompt_cmd_input().read(cx).value().is_empty());
        assert!(
            !view
                .read(cx)
                .prompt_title_input()
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(
            !view
                .read(cx)
                .prompt_body_input()
                .read(cx)
                .value()
                .is_empty()
        );

        for (label_id, input_id, expected_label, aria_needle) in [
            (
                "settings-prompt-cmd-label",
                "settings-prompt-cmd-input",
                "Shortcut",
                "shortcut",
            ),
            (
                "settings-prompt-title-label",
                "settings-prompt-title-input",
                "Title",
                "title",
            ),
            (
                "settings-prompt-desc-label",
                "settings-prompt-desc-input",
                "Description",
                "description",
            ),
        ] {
            assert_label_above_input(window, label_id, input_id, expected_label, "prompt edit");
            let aria = window
                .find(input_id)
                .label()
                .expect("input aria label")
                .to_lowercase();
            assert!(aria.contains(aria_needle), "{input_id}: {aria:?}");
        }
        assert_eq!(
            window.find("settings-prompt-body-label").label(),
            Some("Prompt")
        );
        let body_hint_el = window.find("settings-prompt-body-hint");
        let body_hint = body_hint_el
            .label()
            .expect("persistent variable syntax helper");
        for token in [
            "{{variable}}",
            "{{clipboard}}",
            "{{date}}",
            "{{model}}",
            "{{selection}}",
        ] {
            assert!(
                body_hint.contains(token),
                "prompt body hint {body_hint:?} must include {token}"
            );
        }
        assert_eq!(
            window.find("settings-prompt-cmd-input").placeholder(),
            Some("/pr-summary")
        );
        assert_eq!(
            window.find("settings-prompt-title-input").placeholder(),
            Some("e.g. PR summary")
        );
        assert_eq!(
            window.find("settings-prompt-desc-input").placeholder(),
            Some("Optional")
        );

        // 3. MCP editor in Stdio Edit mode (all fields filled)
        window.click("settings-nav-MCP Servers", cx);
        window.render_frame(cx);
        window.click("settings-mcp-edit-0", cx);
        window.render_frame(cx);
        assert!(
            !view
                .read(cx)
                .new_mcp_name_input()
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(
            !view
                .read(cx)
                .new_mcp_cmd_input()
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(
            !view
                .read(cx)
                .new_mcp_args_input()
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(
            !view
                .read(cx)
                .new_mcp_timeout_input()
                .read(cx)
                .value()
                .is_empty()
        );

        for (label_id, input_id, expected_label, aria_needle) in [
            (
                "settings-mcp-name-label",
                "settings-mcp-name-input",
                "Name",
                "name",
            ),
            (
                "settings-mcp-cmd-label",
                "settings-mcp-cmd-input",
                "Command",
                "command",
            ),
            (
                "settings-mcp-args-label",
                "settings-mcp-args-input",
                "Arguments",
                "arguments",
            ),
            (
                "settings-mcp-timeout-label",
                "settings-mcp-timeout-input",
                "Timeout (seconds)",
                "timeout (seconds)",
            ),
            (
                "settings-mcp-secret-key-label-0",
                "settings-mcp-secret-key-0",
                "Variable name",
                "variable name",
            ),
            (
                "settings-mcp-secret-val-label-0",
                "settings-mcp-secret-val-0",
                "Secret value",
                "secret value",
            ),
            (
                "settings-mcp-import-path-label",
                "settings-mcp-import-path-input",
                "Config file path",
                "config file path",
            ),
        ] {
            assert_label_above_input(window, label_id, input_id, expected_label, "mcp stdio edit");
            let aria = window
                .find(input_id)
                .label()
                .expect("input aria label")
                .to_lowercase();
            assert!(
                aria.contains(aria_needle),
                "input {input_id} aria_label {aria:?} must contain visible label {aria_needle:?}"
            );
        }
        assert_eq!(
            window.find("settings-mcp-name-input").placeholder(),
            Some("e.g. sqlite")
        );
        assert_eq!(
            window.find("settings-mcp-cmd-input").placeholder(),
            Some("npx")
        );
        assert_eq!(
            window.find("settings-mcp-timeout-input").placeholder(),
            Some("60")
        );
        assert!(
            window
                .find("settings-mcp-timeout-hint")
                .label()
                .is_some_and(|h| h.contains("1–600") && h.contains("60s"))
        );

        // 4. MCP editor in HTTP Edit mode (all fields filled)
        window.click("settings-mcp-edit-1", cx);
        window.render_frame(cx);
        for (label_id, input_id, expected_label, aria_needle) in [
            (
                "settings-mcp-name-label",
                "settings-mcp-name-input",
                "Name",
                "name",
            ),
            (
                "settings-mcp-cmd-label",
                "settings-mcp-cmd-input",
                "Remote URL",
                "remote url",
            ),
            (
                "settings-mcp-client-id-label",
                "settings-mcp-client-id-input",
                "OAuth client ID",
                "oauth client id",
            ),
            (
                "settings-mcp-timeout-label",
                "settings-mcp-timeout-input",
                "Timeout (seconds)",
                "timeout (seconds)",
            ),
            (
                "settings-mcp-secret-key-label-0",
                "settings-mcp-secret-key-0",
                "Header name",
                "header name",
            ),
            (
                "settings-mcp-secret-val-label-0",
                "settings-mcp-secret-val-0",
                "Secret value",
                "secret value",
            ),
        ] {
            assert_label_above_input(window, label_id, input_id, expected_label, "mcp http edit");
            let aria = window
                .find(input_id)
                .label()
                .expect("input aria label")
                .to_lowercase();
            assert!(
                aria.contains(aria_needle),
                "input {input_id} aria_label {aria:?} must contain visible label {aria_needle:?}"
            );
        }
        assert_eq!(
            window.find("settings-mcp-client-id-input").placeholder(),
            Some("Optional")
        );
        assert!(
            window
                .find("settings-mcp-client-id-hint")
                .label()
                .is_some_and(|h| h.contains("Optional"))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_682_editor_labels_fit_cleanly_at_1024x700_and_140_scale(cx: &mut TestAppContext) {
    for scale in [1.0_f32, 1.4_f32] {
        let mut state = demo_showcase_state();
        state.sidebar_collapsed = false;
        state.ui_font_scale = scale;
        state.presets[0].default_model = Some("gpt-4.1".into());
        state.presets[0].default_params.temperature = Some(0.7);
        state.presets[0].default_params.top_p = Some(0.95);
        state.presets[0].default_params.max_tokens = Some(4096);
        state.mcp_servers = mcp_stdio_and_http_fixture();
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Presets;

        let (handle, _, _) = mount_window_with_size(cx, state, size(px(1024.), px(700.)));
        let pct = (scale * 100.0) as u32;

        cx.update_window(handle.into(), |_, window, cx| {
            let check_ids = |window: &gpui_kit::Window,
                             ids: &[&'static str],
                             inputs: &[&'static str],
                             ctx: &str| {
                let pane = window.find("settings-content-pane").bounds();
                let pane_left: f32 = pane.left().into();
                let pane_right: f32 = pane.right().into();
                for id in ids {
                    assert_in_horizontal_bounds(window, *id, pane_left, pane_right, ctx);
                }
                for id in inputs {
                    let b = assert_in_horizontal_bounds(window, *id, pane_left, pane_right, ctx);
                    assert!(
                        f32::from(b.size.width) >= 95.0,
                        "{ctx}: input {id} too narrow ({:.1}px)",
                        f32::from(b.size.width)
                    );
                }
            };

            // Presets
            window.render_frame(cx);
            scroll_settings_until_visible(window, "settings-edit-preset-0", cx);
            window.click("settings-edit-preset-0", cx);
            window.render_frame(cx);
            let ctx = format!("presets 1024x700 @{pct}%");
            check_ids(
                window,
                &[
                    "settings-preset-name-label",
                    "settings-preset-desc-label",
                    "settings-preset-icon-label",
                    "settings-preset-model-label",
                    "settings-preset-temp-label",
                    "settings-preset-temp-hint",
                    "settings-preset-top-p-label",
                    "settings-preset-top-p-hint",
                    "settings-preset-max-tokens-label",
                    "settings-preset-prompt-label",
                ],
                &[
                    "settings-preset-name-input",
                    "settings-preset-desc-input",
                    "settings-preset-icon-input",
                    "settings-preset-model-input",
                    "settings-preset-temp-input",
                    "settings-preset-top-p-input",
                    "settings-preset-max-tokens-input",
                ],
                &ctx,
            );
            assert_label_above_input(
                window,
                "settings-preset-max-tokens-label",
                "settings-preset-max-tokens-input",
                "Max response length (tokens)",
                &ctx,
            );

            // Prompts
            window.click("settings-nav-Prompts", cx);
            window.render_frame(cx);
            scroll_settings_until_visible(window, "settings-edit-prompt-0", cx);
            window.click("settings-edit-prompt-0", cx);
            window.render_frame(cx);
            let ctx = format!("prompts 1024x700 @{pct}%");
            check_ids(
                window,
                &[
                    "settings-prompt-cmd-label",
                    "settings-prompt-title-label",
                    "settings-prompt-desc-label",
                    "settings-prompt-body-label",
                    "settings-prompt-body-hint",
                    "settings-prompt-json-label",
                ],
                &[
                    "settings-prompt-cmd-input",
                    "settings-prompt-title-input",
                    "settings-prompt-desc-input",
                ],
                &ctx,
            );

            // MCP Stdio
            window.click("settings-nav-MCP Servers", cx);
            window.render_frame(cx);
            scroll_settings_until_visible(window, "settings-mcp-edit-0", cx);
            window.click("settings-mcp-edit-0", cx);
            window.render_frame(cx);
            let ctx = format!("mcp-stdio 1024x700 @{pct}%");
            check_ids(
                window,
                &[
                    "settings-mcp-name-label",
                    "settings-mcp-cmd-label",
                    "settings-mcp-args-label",
                    "settings-mcp-timeout-label",
                    "settings-mcp-timeout-hint",
                    "settings-mcp-secret-key-label-0",
                    "settings-mcp-secret-val-label-0",
                    "settings-mcp-import-path-label",
                ],
                &[
                    "settings-mcp-name-input",
                    "settings-mcp-cmd-input",
                    "settings-mcp-args-input",
                    "settings-mcp-timeout-input",
                    "settings-mcp-secret-key-0",
                    "settings-mcp-secret-val-0",
                    "settings-mcp-import-path-input",
                ],
                &ctx,
            );
            assert_label_above_input(
                window,
                "settings-mcp-cmd-label",
                "settings-mcp-cmd-input",
                "Command",
                &ctx,
            );

            // MCP HTTP
            scroll_settings_until_visible(window, "settings-mcp-edit-1", cx);
            window.click("settings-mcp-edit-1", cx);
            window.render_frame(cx);
            let ctx = format!("mcp-http 1024x700 @{pct}%");
            check_ids(
                window,
                &[
                    "settings-mcp-name-label",
                    "settings-mcp-cmd-label",
                    "settings-mcp-client-id-label",
                    "settings-mcp-client-id-hint",
                    "settings-mcp-timeout-label",
                    "settings-mcp-secret-key-label-0",
                    "settings-mcp-secret-val-label-0",
                ],
                &[
                    "settings-mcp-name-input",
                    "settings-mcp-cmd-input",
                    "settings-mcp-client-id-input",
                    "settings-mcp-timeout-input",
                    "settings-mcp-secret-key-0",
                    "settings-mcp-secret-val-0",
                ],
                &ctx,
            );
            assert_label_above_input(
                window,
                "settings-mcp-cmd-label",
                "settings-mcp-cmd-input",
                "Remote URL",
                &ctx,
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn custom_keybinding_override_rebinds_live_action_and_updates_settings_cheatsheet_and_palette(
    cx: &mut TestAppContext,
) {
    use shale_core::shortcut::{KeymapBindingTarget, KeymapOverrideBlock};
    use std::collections::BTreeMap;

    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    state.sidebar_collapsed = false;
    let (handle, view, _commands) = mount_window(cx, state);

    let old_sidebar = mod_shortcut("b");
    let new_sidebar = if cfg!(target_os = "macos") {
        "cmd-alt-b"
    } else {
        "ctrl-alt-b"
    };
    let expected_sidebar_label = if cfg!(target_os = "macos") {
        "⌘⌥B"
    } else {
        "Ctrl+Alt+B"
    };
    let new_search = "alt-shift-f";
    let expected_search_label = if cfg!(target_os = "macos") {
        "⌥⇧F"
    } else {
        "Alt+Shift+F"
    };

    cx.update_window(handle.into(), |_, window, cx| {
        // Apply overrides via CoreEvent::PreferencesLoaded (same path as startup/sync).
        let mut prefs = view.read(cx).state().to_preferences();
        prefs.keybindings = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([
                (
                    new_sidebar.to_owned(),
                    KeymapBindingTarget::action("shale::ToggleSidebar"),
                ),
                (
                    new_search.to_owned(),
                    KeymapBindingTarget::action("shale::OpenGlobalSearch"),
                ),
                (
                    "not-a-key".to_owned(),
                    KeymapBindingTarget::action("shale::NewChat"),
                ),
                (
                    "ctrl-alt-9".to_owned(),
                    KeymapBindingTarget::action("shale::UnknownAction"),
                ),
            ]),
        }];
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Invalid entries surface as warnings without panicking.
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.level == shale_core::NotificationLevel::Warning
                    && n.title == "Invalid keybinding override"),
            "invalid keymap entries must emit warning notifications"
        );

        // Settings rows reflect the active customized bindings.
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleSidebar").label(),
            Some(format!("Toggle sidebar: {expected_sidebar_label}").as_str())
        );
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenGlobalSearch")
                .label(),
            Some(format!("Search all chats: {expected_search_label}").as_str())
        );

        // Old default chord no longer toggles sidebar; new chord does.
        assert!(!view.read(cx).state().sidebar_collapsed);
        window.press(&old_sidebar, cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().sidebar_collapsed,
            "old default chord must no longer toggle the sidebar"
        );
        window.press(new_sidebar, cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().sidebar_collapsed,
            "new customized chord must toggle the sidebar"
        );
        window.press(new_sidebar, cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().sidebar_collapsed);

        // Rebinding OpenGlobalSearch to a custom chord works live.
        window.press(new_search, cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);
        window.press("escape", cx);
        window.render_frame(cx);

        // Command Palette badge reflects customized OpenGlobalSearch and ToggleSidebar chords.
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |s, cx| s.set_value("Toggle sidebar", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-shortcut-0").label(),
            Some(expected_sidebar_label),
            "palette badge must show customized ToggleSidebar binding"
        );
        palette_input.update(cx, |s, cx| s.set_value("Search all chats", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-shortcut-0").label(),
            Some(expected_search_label),
            "palette badge must show customized OpenGlobalSearch binding"
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // Keyboard Cheat-Sheet renders customized rows for both actions.
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().keyboard_cheatsheet_open);
        assert_eq!(
            window.find("cheatsheet-row-Toggle sidebar").label(),
            Some(format!("Toggle sidebar: {expected_sidebar_label}").as_str())
        );
        assert_eq!(
            window.find("cheatsheet-row-Search all chats").label(),
            Some(format!("Search all chats: {expected_search_label}").as_str())
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // Global shortcut rules now reflect the customized in-app binding.
        let global_new = if cfg!(target_os = "macos") {
            "Super+Alt+B"
        } else {
            "Ctrl+Alt+B"
        };
        let global_old = if cfg!(target_os = "macos") {
            "Super+B"
        } else {
            "Ctrl+B"
        };
        assert!(
            view.read(cx)
                .state()
                .validate_global_shortcut(global_new)
                .is_err()
        );
        assert!(
            view.read(cx)
                .state()
                .validate_global_shortcut(global_old)
                .is_ok()
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn in_app_keybinding_recorder_conflict_detection_reset_and_file_fallback(cx: &mut TestAppContext) {
    use shale_core::shortcut::{KeymapBindingTarget, KeymapOverrideBlock};
    use std::collections::BTreeMap;

    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    state.global_quick_ask_shortcut = "Alt+Space".into();
    state.file_keybindings = vec![KeymapOverrideBlock {
        context: Some("Shale".to_owned()),
        bindings: BTreeMap::from([(
            "alt-shift-f".to_owned(),
            KeymapBindingTarget::action("shale::OpenGlobalSearch"),
        )]),
    }];
    let (handle, view, commands) = mount_state(cx, state, size(px(1440.), px(900.)));

    cx.update_window(handle.into(), |_, window, cx| {
        // Apply startup file_keybindings through the same PreferencesLoaded path.
        let prefs = view.read(cx).state().to_preferences();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenGlobalSearch")
                .label(),
            Some(if cfg!(target_os = "macos") {
                "Search all chats: ⌥⇧F"
            } else {
                "Search all chats: Alt+Shift+F"
            })
        );

        // 1. Conflict against another in-app action (Command Palette) is rejected.
        commands.lock().unwrap().clear();
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().recording_in_app_action.as_deref(),
            Some("shale::ToggleSidebar")
        );
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().recording_in_app_action.is_none());
        assert!(
            view.read(cx)
                .state()
                .in_app_shortcut_conflict
                .as_deref()
                .is_some_and(|m| m.contains("Command Palette"))
        );
        assert!(window.try_find("in-app-hotkey-conflict-banner").is_some());
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SavePreferences { .. })),
            "conflicting rebind must not emit SavePreferences"
        );

        // 2. Conflict against the active global Quick Ask hotkey (Alt+Space) is rejected.
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        window.press("alt-space", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .in_app_shortcut_conflict
                .as_deref()
                .is_some_and(|m| m.contains("global Quick Ask hotkey"))
        );

        // 3. Escape cancels recording without changing bindings.
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().recording_in_app_action.is_none());

        // 4. Valid chord rebinds live, persists preferences, and shows Reset button.
        let new_sidebar = if cfg!(target_os = "macos") {
            "cmd-alt-b"
        } else {
            "ctrl-alt-b"
        };
        commands.lock().unwrap().clear();
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        window.press(new_sidebar, cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().in_app_shortcut_conflict.is_none());
        assert!(
            window
                .try_find("keybinding-reset-shale::ToggleSidebar")
                .is_some()
        );
        assert!(window.try_find("keybindings-reset-all-btn").is_some());
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::SavePreferences { preferences, .. }
                    if !preferences.keybindings.is_empty()
            )),
            "valid rebind must emit SavePreferences with updated keybindings"
        );
        // Verify live action dispatch uses new chord only.
        assert!(!view.read(cx).state().sidebar_collapsed);
        window.press(&mod_shortcut("b"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        window.press(new_sidebar, cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().sidebar_collapsed);

        // 5. Override OpenGlobalSearch on top of keymap.json, then reset single action falls back to keymap.json.
        scroll_settings_until_visible(window, "keybinding-record-shale::OpenGlobalSearch", cx);
        window.click("keybinding-record-shale::OpenGlobalSearch", cx);
        window.render_frame(cx);
        window.press("alt-shift-g", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenGlobalSearch")
                .label(),
            Some(if cfg!(target_os = "macos") {
                "Search all chats: ⌥⇧G"
            } else {
                "Search all chats: Alt+Shift+G"
            })
        );
        scroll_settings_until_visible(window, "keybinding-reset-shale::OpenGlobalSearch", cx);
        window.click("keybinding-reset-shale::OpenGlobalSearch", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenGlobalSearch")
                .label(),
            Some(if cfg!(target_os = "macos") {
                "Search all chats: ⌥⇧F"
            } else {
                "Search all chats: Alt+Shift+F"
            })
        );

        // 6. Reset all defaults clears remaining user overrides and restores ToggleSidebar.
        commands.lock().unwrap().clear();
        scroll_settings_until_visible(window, "keybindings-reset-all-btn", cx);
        window.click("keybindings-reset-all-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().keybindings.is_empty());
        assert!(window.try_find("keybindings-reset-all-btn").is_none());
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::SavePreferences { preferences, .. }
                    if preferences.keybindings.is_empty()
            )),
            "reset all defaults must persist empty keybindings"
        );
        let before = view.read(cx).state().sidebar_collapsed;
        window.press(&mod_shortcut("b"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_collapsed, !before);
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_keybindings_compact_1024x700_at_140_zoom_keeps_controls_in_bounds(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    state.in_app_shortcut_conflict = Some(
        "Ctrl+K is already used by 'Command Palette'. Choose another shortcut or reset 'Command Palette' first.".into(),
    );
    shale_core::shortcut::set_action_keybinding(
        &mut state.keybindings,
        None,
        "shale::ToggleSidebar",
        if cfg!(target_os = "macos") {
            "cmd-alt-b"
        } else {
            "ctrl-alt-b"
        },
    );
    let (handle, view, _commands) = mount_state(cx, state, size(px(1024.), px(700.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let prefs = view.read(cx).state().to_preferences();
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.40, cx);
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let card_bounds = window.find("in-app-keybindings-card").bounds();
        let (left, right) = (
            f32::from(card_bounds.left()),
            f32::from(card_bounds.right()),
        );
        assert_in_horizontal_bounds(
            window,
            "keybindings-reset-all-btn",
            left,
            right,
            "1024x700@140%",
        );
        assert_in_horizontal_bounds(
            window,
            "in-app-hotkey-conflict-banner",
            left,
            right,
            "1024x700@140%",
        );
        assert_in_horizontal_bounds(
            window,
            "keybinding-row-shale::ToggleSidebar",
            left,
            right,
            "1024x700@140%",
        );
        assert_in_horizontal_bounds(
            window,
            "keybinding-record-shale::ToggleSidebar",
            left,
            right,
            "1024x700@140%",
        );
        assert_in_horizontal_bounds(
            window,
            "keybinding-unbind-shale::ToggleSidebar",
            left,
            right,
            "1024x700@140%",
        );
        assert_in_horizontal_bounds(
            window,
            "keybinding-reset-shale::ToggleSidebar",
            left,
            right,
            "1024x700@140%",
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_keybindings_unbind_button_rebind_reset_and_file_override_flow(cx: &mut TestAppContext) {
    use shale_core::shortcut::{KeymapBindingTarget, KeymapOverrideBlock};
    use std::collections::BTreeMap;

    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    state.sidebar_collapsed = false;
    state.file_keybindings = vec![KeymapOverrideBlock {
        context: Some("Shale".to_owned()),
        bindings: BTreeMap::from([(
            "alt-shift-f".to_owned(),
            KeymapBindingTarget::action("shale::OpenGlobalSearch"),
        )]),
    }];
    let (handle, view, commands) = mount_state(cx, state, size(px(1440.), px(900.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let prefs = view.read(cx).state().to_preferences();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Bound actions show Unbind; unbound-by-default actions do not.
        scroll_settings_until_visible(window, "keybinding-unbind-shale::ToggleSidebar", cx);
        assert!(
            window
                .try_find("keybinding-unbind-shale::ToggleSidebar")
                .is_some()
        );
        scroll_settings_until_visible(window, "keybinding-row-shale::ToggleArenaBlindMode", cx);
        assert!(
            window
                .try_find("keybinding-unbind-shale::ToggleArenaBlindMode")
                .is_none(),
            "already-unbound action must not render an Unbind button"
        );

        // 1. Unbind ToggleSidebar via UI button -> chip shows Unbound, Reset appears, default key stops firing.
        commands.lock().unwrap().clear();
        scroll_settings_until_visible(window, "keybinding-unbind-shale::ToggleSidebar", cx);
        window.click("keybinding-unbind-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleSidebar").label(),
            Some("Toggle sidebar: Unbound")
        );
        assert!(
            window
                .try_find("keybinding-unbind-shale::ToggleSidebar")
                .is_none()
        );
        assert!(
            window
                .try_find("keybinding-reset-shale::ToggleSidebar")
                .is_some()
        );
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::SavePreferences { preferences, .. }
                    if preferences.keybindings.iter().any(|b| {
                        b.bindings
                            .values()
                            .any(|v| v.as_unbind() == Some("shale::ToggleSidebar"))
                    })
            )),
            "clicking Unbind must persist an action-targeted unbind override"
        );

        let before = view.read(cx).state().sidebar_collapsed;
        window.press(&mod_shortcut("b"), cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().sidebar_collapsed,
            before,
            "unbound ToggleSidebar shortcut must not fire"
        );

        // Cheat sheet drops the unbound row.
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cheatsheet-row-Toggle sidebar").is_none(),
            "unbound shortcut must not appear in cheat sheet"
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // 2. Clicking Reset restores ToggleSidebar's default binding.
        scroll_settings_until_visible(window, "keybinding-reset-shale::ToggleSidebar", cx);
        window.click("keybinding-reset-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("keybinding-unbind-shale::ToggleSidebar")
                .is_some()
        );
        assert!(
            window
                .try_find("keybinding-reset-shale::ToggleSidebar")
                .is_none()
        );
        window.press(&mod_shortcut("b"), cx);
        window.render_frame(cx);
        assert_ne!(view.read(cx).state().sidebar_collapsed, before);
        window.press(&mod_shortcut("b"), cx);
        window.render_frame(cx);

        // 3. Unbind a keymap.json-overridden action (OpenGlobalSearch) and verify Reset restores keymap.json.
        scroll_settings_until_visible(window, "keybinding-unbind-shale::OpenGlobalSearch", cx);
        window.click("keybinding-unbind-shale::OpenGlobalSearch", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenGlobalSearch")
                .label(),
            Some("Search all chats: Unbound")
        );
        window.press("alt-shift-f", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().global_search_open,
            "unbound keymap.json chord must not open Global Search"
        );
        scroll_settings_until_visible(window, "keybinding-reset-shale::OpenGlobalSearch", cx);
        window.click("keybinding-reset-shale::OpenGlobalSearch", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenGlobalSearch")
                .label(),
            Some(if cfg!(target_os = "macos") {
                "Search all chats: ⌥⇧F"
            } else {
                "Search all chats: Alt+Shift+F"
            })
        );

        // 4. Record a custom binding on an unbound-by-default action (ToggleArenaBlindMode),
        //    verify it appears in the Cheat Sheet, then Unbind cleans it up completely.
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleArenaBlindMode", cx);
        window.click("keybinding-record-shale::ToggleArenaBlindMode", cx);
        window.render_frame(cx);
        window.press("alt-shift-b", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::ToggleArenaBlindMode")
                .label(),
            Some(if cfg!(target_os = "macos") {
                "Toggle Arena blind mode: ⌥⇧B"
            } else {
                "Toggle Arena blind mode: Alt+Shift+B"
            })
        );
        assert!(
            window
                .try_find("keybinding-unbind-shale::ToggleArenaBlindMode")
                .is_some()
        );

        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("cheatsheet-row-Toggle Arena blind mode")
                .is_some(),
            "custom-bound Arena blind mode must appear in cheat sheet"
        );
        window.press("escape", cx);
        window.render_frame(cx);

        scroll_settings_until_visible(window, "keybinding-unbind-shale::ToggleArenaBlindMode", cx);
        window.click("keybinding-unbind-shale::ToggleArenaBlindMode", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::ToggleArenaBlindMode")
                .label(),
            Some("Toggle Arena blind mode: Unbound")
        );
        assert!(
            view.read(cx).state().keybindings.is_empty(),
            "unbinding a custom-only binding on an unbound-by-default action leaves clean empty overrides"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_keybindings_unbind_then_reuse_freed_chord_keeps_unbound_action_disabled(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    state.inspector_collapsed = true;
    let (handle, view, _commands) = mount_state(cx, state, size(px(1440.), px(900.)));

    let inspector_key = mod_shortcut("i");
    let expected_key_label = if cfg!(target_os = "macos") {
        "⌘I"
    } else {
        "Ctrl+I"
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let prefs = view.read(cx).state().to_preferences();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Click Unbind on ToggleInspector (Cmd/Ctrl+I).
        scroll_settings_until_visible(window, "keybinding-unbind-shale::ToggleInspector", cx);
        window.click("keybinding-unbind-shale::ToggleInspector", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleInspector").label(),
            Some("Toggle inspector: Unbound")
        );

        // 2. Record the freed chord (Cmd/Ctrl+I) on OpenInspectorRequestTab.
        scroll_settings_until_visible(
            window,
            "keybinding-record-shale::OpenInspectorRequestTab",
            cx,
        );
        window.click("keybinding-record-shale::OpenInspectorRequestTab", cx);
        window.render_frame(cx);
        window.press(&inspector_key, cx);
        window.render_frame(cx);

        // OpenInspectorRequestTab has Cmd/Ctrl+I; ToggleInspector MUST stay Unbound!
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenInspectorRequestTab")
                .label(),
            Some(format!("Open Inspector Request tab: {expected_key_label}").as_str())
        );
        scroll_settings_until_visible(window, "keybinding-row-shale::ToggleInspector", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleInspector").label(),
            Some("Toggle inspector: Unbound"),
            "ToggleInspector must NOT resurrect when another action claims its freed chord"
        );
        assert!(
            window
                .try_find("keybinding-unbind-shale::ToggleInspector")
                .is_none(),
            "unbound ToggleInspector must not show Unbind button"
        );
        assert!(
            window
                .try_find("keybinding-reset-shale::ToggleInspector")
                .is_some(),
            "unbound ToggleInspector must keep Reset button"
        );

        // 3. Cheat Sheet shows Open Inspector Request tab and omits Toggle inspector.
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(window.try_find("cheatsheet-row-Toggle inspector").is_none());
        assert_eq!(
            window
                .find("cheatsheet-row-Open Inspector Request tab")
                .label(),
            Some(format!("Open Inspector Request tab: {expected_key_label}").as_str())
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // 4. Simulate preference save/reload (round-trip JSON): both states persist cleanly.
        let saved_json =
            serde_json::to_string(&view.read(cx).state().to_preferences()).expect("serialize");
        let reloaded = shale_core::AppPreferences::decode_stored(&saved_json).preferences;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: reloaded,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        scroll_settings_until_visible(window, "keybinding-row-shale::ToggleInspector", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleInspector").label(),
            Some("Toggle inspector: Unbound")
        );

        // 5. In Chat, Command Palette shows badge on Open Inspector Request tab and none on Toggle inspector.
        view.update(cx, |v, cx| {
            v.state_mut().inspector_collapsed = true;
            v.state_mut().inspector_tab = shale_ui::state::InspectorTab::Overview;
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |s, cx| {
            s.set_value("Open Inspector Request tab", window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Open Inspector Request tab")
        );
        assert_eq!(
            window.find("palette-shortcut-0").label(),
            Some(expected_key_label)
        );
        palette_input.update(cx, |s, cx| {
            s.set_value("Toggle inspector", window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Toggle inspector")
        );
        assert!(
            window.try_find("palette-shortcut-0").is_none(),
            "unbound ToggleInspector must not advertise a shortcut badge in Command Palette"
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // 6. Pressing Cmd/Ctrl+I in Chat dispatches OpenInspectorRequestTab (opening Request tab).
        window.press(&inspector_key, cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert_eq!(
            view.read(cx).state().inspector_tab,
            shale_ui::state::InspectorTab::Request,
            "Cmd/Ctrl+I must dispatch OpenInspectorRequestTab rather than ToggleInspector"
        );

        // 7. In Settings, clicking Reset on ToggleInspector while OpenInspectorRequestTab holds
        //    Cmd/Ctrl+I surfaces a conflict without destroying OpenInspectorRequestTab.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::Keybindings;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        scroll_settings_until_visible(window, "keybinding-reset-shale::ToggleInspector", cx);
        window.click("keybinding-reset-shale::ToggleInspector", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("in-app-hotkey-conflict-banner").is_some(),
            "resetting ToggleInspector while its default chord is held by another action must show conflict"
        );
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleInspector").label(),
            Some("Toggle inspector: Unbound")
        );
        scroll_settings_until_visible(
            window,
            "keybinding-chip-shale::OpenInspectorRequestTab",
            cx,
        );
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenInspectorRequestTab")
                .label(),
            Some(format!("Open Inspector Request tab: {expected_key_label}").as_str())
        );

        // 8. Unbinding OpenInspectorRequestTab keeps ToggleInspector unbound; then Reset on
        //    ToggleInspector succeeds and restores clean defaults.
        scroll_settings_until_visible(
            window,
            "keybinding-unbind-shale::OpenInspectorRequestTab",
            cx,
        );
        window.click("keybinding-unbind-shale::OpenInspectorRequestTab", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::OpenInspectorRequestTab")
                .label(),
            Some("Open Inspector Request tab: Unbound")
        );
        scroll_settings_until_visible(window, "keybinding-row-shale::ToggleInspector", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleInspector").label(),
            Some("Toggle inspector: Unbound"),
            "unbinding OpenInspectorRequestTab must keep ToggleInspector unbound"
        );

        window.click("keybinding-reset-shale::ToggleInspector", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("keybinding-chip-shale::ToggleInspector").label(),
            Some(format!("Toggle inspector: {expected_key_label}").as_str())
        );
        assert!(
            view.read(cx).state().keybindings.is_empty(),
            "resetting ToggleInspector after freeing its chord leaves clean empty overrides"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_keybindings_unbind_send_prompt_and_approve_tool_independently(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    state.send_mode = shale_core::SendMode::ModEnterSends;
    let (handle, view, commands) = mount_state(cx, state, size(px(1440.), px(900.)));

    let send_chord = mod_shortcut("enter");
    let alt_enter_chord = if cfg!(target_os = "macos") {
        "cmd-alt-enter"
    } else {
        "ctrl-alt-enter"
    };
    let expected_send_label = if cfg!(target_os = "macos") {
        "⌘↵"
    } else {
        "Ctrl+Enter"
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let prefs = view.read(cx).state().to_preferences();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Unbind ApprovePendingTool -> SendPrompt must still send a composer draft via
        //    Cmd/Ctrl+Enter even while a tool approval is pending.
        scroll_settings_until_visible(window, "keybinding-unbind-shale::ApprovePendingTool", cx);
        window.click("keybinding-unbind-shale::ApprovePendingTool", cx);
        window.render_frame(cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::ApprovePendingTool")
                .label(),
            Some("Approve tool call: Unbound")
        );
        scroll_settings_until_visible(window, "keybinding-chip-shale::SendPrompt", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::SendPrompt").label(),
            Some(format!("Send prompt: {expected_send_label}").as_str())
        );

        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);
        assert!(
            view.read(cx).state().first_pending_tool_call().is_some(),
            "demo_showcase_state must have a pending tool approval"
        );
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.focus(window, cx);
            input.set_value("hello while approval waits", window, cx);
        });
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.press(&send_chord, cx);
        window.render_frame(cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SendMessage { .. })),
            "unbinding ApprovePendingTool must keep SendPrompt working in composer while approval waits"
        );
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::ApproveToolCall { .. })),
            "unbound ApprovePendingTool must not fire"
        );

        // Reset ApprovePendingTool, then test the reverse: unbind SendPrompt.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::Keybindings;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        scroll_settings_until_visible(window, "keybinding-reset-shale::ApprovePendingTool", cx);
        window.click("keybinding-reset-shale::ApprovePendingTool", cx);
        window.render_frame(cx);

        // 2. Unbind SendPrompt -> ApprovePendingTool must still work outside the composer in
        //    Shale && PendingApproval, AND rebinding ApprovePendingTool must NOT resurrect SendPrompt.
        scroll_settings_until_visible(window, "keybinding-unbind-shale::SendPrompt", cx);
        window.click("keybinding-unbind-shale::SendPrompt", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("keybinding-chip-shale::SendPrompt").label(),
            Some("Send prompt: Unbound")
        );
        scroll_settings_until_visible(window, "keybinding-chip-shale::ApprovePendingTool", cx);
        assert_eq!(
            window
                .find("keybinding-chip-shale::ApprovePendingTool")
                .label(),
            Some(format!("Approve tool call: {expected_send_label}").as_str())
        );

        // Rebind ApprovePendingTool to Cmd/Ctrl+Alt+Enter -> SendPrompt must STAY Unbound.
        scroll_settings_until_visible(window, "keybinding-record-shale::ApprovePendingTool", cx);
        window.click("keybinding-record-shale::ApprovePendingTool", cx);
        window.render_frame(cx);
        window.press(alt_enter_chord, cx);
        window.render_frame(cx);
        scroll_settings_until_visible(window, "keybinding-chip-shale::SendPrompt", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::SendPrompt").label(),
            Some("Send prompt: Unbound"),
            "rebinding ApprovePendingTool must never clear SendPrompt's unbind"
        );

        // Reset ApprovePendingTool back to Cmd/Ctrl+Enter -> SendPrompt stays Unbound, and
        // ApprovePendingTool dispatches outside the composer while PendingApproval is active.
        scroll_settings_until_visible(window, "keybinding-reset-shale::ApprovePendingTool", cx);
        window.click("keybinding-reset-shale::ApprovePendingTool", cx);
        window.render_frame(cx);
        scroll_settings_until_visible(window, "keybinding-chip-shale::SendPrompt", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::SendPrompt").label(),
            Some("Send prompt: Unbound"),
            "resetting ApprovePendingTool must never clear SendPrompt's unbind"
        );

        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
        });
        composer.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);
        window.render_frame(cx);
        window.dispatch_event(
            gpui_kit::PlatformInput::ModifiersChanged(gpui_kit::ModifiersChangedEvent::default()),
            cx,
        );
        commands.lock().unwrap().clear();
        window.press(&send_chord, cx);
        window.render_frame(cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::ApproveToolCall { .. })),
            "unbinding SendPrompt must keep ApprovePendingTool working outside the composer"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_keybindings_unbind_diff_hunk_and_folder_move_then_rebind_alt_up_works_in_sidebar(
    cx: &mut TestAppContext,
) {
    let f1 = shale_core::Folder::new("Alpha", 0);
    let f2 = shale_core::Folder::new("Beta", 1);
    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = false;
    state.folders = vec![f1.clone(), f2.clone()];
    state.sidebar_collapsed = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    let active_id = state.active_conversation_id().expect("active chat");
    let (handle, view, commands) = mount_state(cx, state, size(px(1440.), px(900.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let prefs = view.read(cx).state().to_preferences();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Unbind BOTH PrevDiffHunk and MoveFolderUp, then assign Alt+Up to ArchiveActiveConversation.
        scroll_settings_until_visible(window, "keybinding-unbind-shale::PrevDiffHunk", cx);
        window.click("keybinding-unbind-shale::PrevDiffHunk", cx);
        window.render_frame(cx);
        scroll_settings_until_visible(window, "keybinding-unbind-shale::MoveFolderUp", cx);
        window.click("keybinding-unbind-shale::MoveFolderUp", cx);
        window.render_frame(cx);

        scroll_settings_until_visible(
            window,
            "keybinding-record-shale::ArchiveActiveConversation",
            cx,
        );
        window.click("keybinding-record-shale::ArchiveActiveConversation", cx);
        window.render_frame(cx);
        window.press("alt-up", cx);
        window.render_frame(cx);

        // Both previously bound Alt+Up actions stay Unbound; ArchiveActiveConversation holds Alt+Up.
        scroll_settings_until_visible(window, "keybinding-chip-shale::PrevDiffHunk", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::PrevDiffHunk").label(),
            Some("Prev Diff Hunk: Unbound")
        );
        scroll_settings_until_visible(window, "keybinding-chip-shale::MoveFolderUp", cx);
        assert_eq!(
            window.find("keybinding-chip-shale::MoveFolderUp").label(),
            Some("Move Folder Up: Unbound")
        );

        // Switch to Chat, focus ShaleSidebarList on Beta (index 1), and press Alt+Up ->
        // ArchiveActiveConversation MUST dispatch even in ShaleSidebarList, without moving folders!
        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);
        window.click(("sidebar-folder-name", 1usize), cx);
        window.render_frame(cx);
        assert_eq!(window.find("sidebar-thread-scroll").focused(), Some(true));
        commands.lock().unwrap().clear();
        window.press("alt-up", cx);
        window.render_frame(cx);
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::ArchiveConversation {
                    conversation_id,
                    archived: true
                } if *conversation_id == active_id
            )),
            "Alt+Up reassigned to ArchiveActiveConversation must work even when ShaleSidebarList has focus"
        );
        let folder_ids: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(
            folder_ids,
            vec![f1.id, f2.id],
            "unbound MoveFolderUp must not reorder folders on Alt+Up"
        );
    })
    .unwrap();
}
