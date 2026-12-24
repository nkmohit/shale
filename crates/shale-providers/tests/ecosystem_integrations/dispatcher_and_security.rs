use super::*;

#[test]
fn unified_dispatcher_detects_all_five_apps_by_path_hint() {
    let claude = detect_and_import_external_config(
        Some("/Users/alice/Library/Application Support/Claude/claude_desktop_config.json"),
        r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","server-fs"]}}}"#,
    )
    .expect("claude");
    assert_eq!(claude.source, ExternalAppKind::ClaudeDesktop);
    assert_eq!(claude.mcp_servers.len(), 1);

    let cursor = detect_and_import_external_config(
        Some(r"C:\Users\alice\.cursor\mcp.json"),
        r#"{"mcpServers":{"docs":{"url":"https://mcp.example.com/sse"}}}"#,
    )
    .expect("cursor");
    assert_eq!(cursor.source, ExternalAppKind::Cursor);
    assert_eq!(cursor.mcp_servers.len(), 1);

    let vscode = detect_and_import_external_config(
        Some("/workspace/.vscode/mcp.json"),
        r#"{"servers":{"git":{"command":"uvx","args":["mcp-server-git"]}}}"#,
    )
    .expect("vscode");
    assert_eq!(vscode.source, ExternalAppKind::VsCode);
    assert_eq!(vscode.mcp_servers.len(), 1);

    let zed = detect_and_import_external_config(
        Some("~/.config/zed/settings.json"),
        r#"{"context_servers":{"m":{"command":"npx","args":["mcp"]}}}"#,
    )
    .expect("zed");
    assert_eq!(zed.source, ExternalAppKind::Zed);
    assert_eq!(zed.mcp_servers.len(), 1);

    let cont = detect_and_import_external_config(
        Some("~/.continue/config.json"),
        r#"{"models":[{"provider":"groq","model":"llama-3.3-70b-versatile"}]}"#,
    )
    .expect("continue");
    assert_eq!(cont.source, ExternalAppKind::Continue);
    assert_eq!(cont.provider_models.len(), 1);
}

#[test]
fn unified_dispatcher_auto_detects_all_five_apps_without_path_hint() {
    let claude = detect_and_import_external_config(
        None,
        r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","server-fs"]}}}"#,
    )
    .expect("auto claude");
    assert_eq!(claude.source, ExternalAppKind::ClaudeDesktop);

    let cursor = detect_and_import_external_config(
        None,
        r#"{"mcpServers":{"remote":{"url":"https://mcp.example.com/sse"}}}"#,
    )
    .expect("auto cursor");
    assert_eq!(cursor.source, ExternalAppKind::Cursor);

    let vscode = detect_and_import_external_config(
        None,
        r#"{"servers":{"git":{"command":"uvx","args":["mcp-server-git"]}}}"#,
    )
    .expect("auto vscode");
    assert_eq!(vscode.source, ExternalAppKind::VsCode);

    let zed = detect_and_import_external_config(
        None,
        r#"{"language_models":{"ollama":{"api_url":"http://127.0.0.1:11434","available_models":[{"name":"llama3.3:70b"}]}}}"#,
    )
    .expect("auto zed");
    assert_eq!(zed.source, ExternalAppKind::Zed);
    assert_eq!(zed.provider_models.len(), 1);

    let cont = detect_and_import_external_config(
        None,
        r#"{"models":[{"provider":"deepseek","model":"deepseek-chat"}]}"#,
    )
    .expect("auto continue");
    assert_eq!(cont.source, ExternalAppKind::Continue);

    assert!(matches!(
        detect_and_import_external_config(None, r#"{"unrelated": true}"#),
        Err(ProviderError::InvalidConfig(_))
    ));
}

#[test]
fn default_external_config_paths_cover_macos_linux_and_windows_without_disk_io() {
    // Use a guaranteed-nonexistent synthetic home path to prove zero filesystem reads occur.
    let fake_home = Path::new("/nonexistent-shale-test-home-dir");

    for platform in [
        TargetPlatform::MacOs,
        TargetPlatform::Linux,
        TargetPlatform::Windows,
    ] {
        let candidates = external_config_paths_for_platform(platform, fake_home);
        assert_eq!(candidates.len(), 6);
        for app in [
            ExternalAppKind::ClaudeDesktop,
            ExternalAppKind::Cursor,
            ExternalAppKind::VsCode,
            ExternalAppKind::Zed,
            ExternalAppKind::Continue,
        ] {
            let entry = candidates
                .iter()
                .find(|c| c.app == app)
                .expect("candidate present");
            assert_eq!(entry.platform, platform);
            assert!(entry.path.starts_with(fake_home));
            assert!(!entry.description.is_empty());
        }
        // Continue ignores `config.json` when `config.yaml` exists.
        let continue_files: Vec<_> = candidates
            .iter()
            .filter(|c| c.app == ExternalAppKind::Continue)
            .filter_map(|c| c.path.file_name().and_then(|name| name.to_str()))
            .collect();
        assert_eq!(continue_files, ["config.yaml", "config.json"]);
    }

    let mac = external_config_paths_for_platform(TargetPlatform::MacOs, fake_home);
    assert!(
        mac.iter()
            .find(|c| c.app == ExternalAppKind::ClaudeDesktop)
            .expect("mac claude")
            .path
            .to_string_lossy()
            .replace('\\', "/")
            .contains("Library/Application Support/Claude/claude_desktop_config.json")
    );

    let win = external_config_paths_for_platform(TargetPlatform::Windows, fake_home);
    assert!(
        win.iter()
            .find(|c| c.app == ExternalAppKind::Zed)
            .expect("win zed")
            .path
            .to_string_lossy()
            .replace('\\', "/")
            .contains("AppData")
    );

    // Live platform helper also succeeds without touching disk.
    let current = default_external_config_paths();
    assert_eq!(current.len(), 6);
}

/// Resolves `app`'s path from `vars`, with `/` separators so results match on every host.
fn resolve_config_path(
    app: ExternalAppKind,
    platform: TargetPlatform,
    vars: &[(&str, &str)],
) -> Option<String> {
    external_config_path_from_env(app, platform, |name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.into())
    })
    .map(|path| path.to_string_lossy().replace('\\', "/"))
}

#[test]
fn linux_config_paths_honor_absolute_xdg_config_home() {
    let app_files = [
        (
            ExternalAppKind::ClaudeDesktop,
            "Claude/claude_desktop_config.json",
        ),
        (ExternalAppKind::VsCode, "Code/User/mcp.json"),
        (ExternalAppKind::Zed, "zed/settings.json"),
    ];
    let home = ("HOME", "/home/u");
    for (app, file) in app_files {
        let resolve = |vars: &[(&str, &str)]| resolve_config_path(app, TargetPlatform::Linux, vars);
        let custom = Some(format!("/home/u/.xdg/{file}"));
        let fallback = Some(format!("/home/u/.config/{file}"));

        assert_eq!(
            resolve(&[home, ("XDG_CONFIG_HOME", "/home/u/.xdg")]),
            custom
        );
        assert_eq!(resolve(&[("XDG_CONFIG_HOME", "/home/u/.xdg")]), custom);
        assert_eq!(resolve(&[home]), fallback);
        // The XDG spec says that empty and relative values must be ignored.
        assert_eq!(resolve(&[home, ("XDG_CONFIG_HOME", "")]), fallback);
        assert_eq!(resolve(&[home, ("XDG_CONFIG_HOME", ".xdg")]), fallback);
        assert_eq!(resolve(&[]), None);
        assert_eq!(resolve(&[("HOME", "")]), None);
    }

    // Cursor keeps this file in the home directory, not in the XDG config directory.
    assert_eq!(
        resolve_config_path(
            ExternalAppKind::Cursor,
            TargetPlatform::Linux,
            &[home, ("XDG_CONFIG_HOME", "/home/u/.xdg")],
        )
        .as_deref(),
        Some("/home/u/.cursor/mcp.json")
    );
}

#[test]
fn windows_config_paths_prefer_userprofile_over_home() {
    let msys_home = ("HOME", r"C:\msys64\home\u");
    let profile = ("USERPROFILE", r"C:\Users\u");
    let resolve = |app, vars: &[(&str, &str)]| {
        resolve_config_path(app, TargetPlatform::Windows, vars).expect("path resolves")
    };

    assert_eq!(
        resolve(ExternalAppKind::Cursor, &[msys_home, profile]),
        "C:/Users/u/.cursor/mcp.json"
    );
    assert_eq!(
        resolve(ExternalAppKind::Cursor, &[msys_home]),
        "C:/msys64/home/u/.cursor/mcp.json"
    );
    assert_eq!(
        resolve(ExternalAppKind::VsCode, &[msys_home, profile]),
        "C:/Users/u/AppData/Roaming/Code/User/mcp.json"
    );
    assert_eq!(
        resolve(
            ExternalAppKind::Zed,
            &[msys_home, profile, ("APPDATA", r"D:\Roaming")]
        ),
        "D:/Roaming/Zed/settings.json"
    );
}

#[test]
fn macos_config_paths_use_home_and_ignore_other_platforms_variables() {
    let vars = [
        ("HOME", "/Users/u"),
        ("USERPROFILE", "/elsewhere"),
        ("APPDATA", "/elsewhere"),
        ("XDG_CONFIG_HOME", "/elsewhere"),
    ];
    for (app, expected) in [
        (
            ExternalAppKind::ClaudeDesktop,
            "/Users/u/Library/Application Support/Claude/claude_desktop_config.json",
        ),
        (ExternalAppKind::Cursor, "/Users/u/.cursor/mcp.json"),
        (
            ExternalAppKind::VsCode,
            "/Users/u/Library/Application Support/Code/User/mcp.json",
        ),
        (ExternalAppKind::Zed, "/Users/u/.config/zed/settings.json"),
    ] {
        assert_eq!(
            resolve_config_path(app, TargetPlatform::MacOs, &vars).as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn secret_classifier_distinguishes_credentials_from_benign_env_and_headers() {
    for secret_key in [
        "OPENAI_API_KEY",
        "GITHUB_PERSONAL_ACCESS_TOKEN",
        "SLACK_BOT_TOKEN",
        "DB_PASSWORD",
        "CLIENT_SECRET",
        "AWS_SECRET_ACCESS_KEY",
        "DATABASE_URL",
        "AUTH_HEADER",
        "PRIVATE_KEY_PEM",
        "WEBHOOK_SIGNING",
    ] {
        assert!(
            is_secret_env_key(secret_key),
            "expected `{secret_key}` to be classified as secret"
        );
    }

    for benign_key in [
        "PWD",
        "HOME",
        "PATH",
        "NODE_ENV",
        "RUST_LOG",
        "LOG_LEVEL",
        "PORT",
        "WORKSPACE",
    ] {
        assert!(
            !is_secret_env_key(benign_key),
            "expected `{benign_key}` to be classified as non-secret"
        );
    }

    for secret_val in [
        "sk-proj-1234567890abcdef",
        "ghp_abcdefghijklmnopqrstuvwxyz",
        "xoxb-1234-5678-secret",
        "AIzaSyDemoKeyValue123456789",
        "Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0In0.sig12345",
        "postgres://admin:supersecret@db.internal:5432/app",
    ] {
        assert!(
            looks_like_secret_value(secret_val),
            "expected secret value detection for `{secret_val}`"
        );
    }
    assert!(!looks_like_secret_value("production"));
    assert!(!looks_like_secret_value("http://127.0.0.1:8080"));

    for hdr in ["Authorization", "X-Api-Key", "X-Auth-Token", "Cookie"] {
        assert!(is_secret_header_name(hdr));
    }
    for hdr in ["Accept", "Content-Type", "X-Workspace", "User-Agent"] {
        assert!(!is_secret_header_name(hdr));
    }
}

#[test]
fn config_import_enforces_oversized_input_dos_cap() {
    let huge = " ".repeat(MAX_CONFIG_IMPORT_BYTES + 16);
    assert!(matches!(
        import_claude_desktop_mcp_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_cursor_mcp_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_vscode_mcp_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_zed_settings_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_continue_config_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
}

#[test]
fn secret_leak_audit_across_debug_errors_and_converted_configs() {
    let canary_env = "CANARY_ENV_SECRET_991188";
    let canary_hdr = "CANARY_HDR_SECRET_772266";
    let canary_api = "CANARY_API_SECRET_554433";

    let cursor_json = format!(
        r#"{{
            "mcpServers": {{
                "audit-mcp": {{
                    "url": "https://mcp.example.com/sse",
                    "headers": {{ "Authorization": "Bearer {canary_hdr}" }},
                    "env": {{ "API_KEY": "{canary_env}" }}
                }}
            }}
        }}"#
    );
    let mcp_bundle = detect_and_import_external_config(Some(".cursor/mcp.json"), &cursor_json)
        .expect("cursor import");
    let mcp_debug = format!("{mcp_bundle:?}");
    assert!(
        !mcp_debug.contains(canary_env),
        "env secret leaked in Debug"
    );
    assert!(
        !mcp_debug.contains(canary_hdr),
        "hdr secret leaked in Debug"
    );
    assert!(mcp_debug.contains("[REDACTED]"));

    let cont_json = format!(
        r#"{{
            "models": [{{
                "title": "Audit Groq",
                "provider": "groq",
                "model": "llama-3.3-70b-versatile",
                "apiKey": "{canary_api}"
            }}]
        }}"#
    );
    let cont_bundle = detect_and_import_external_config(Some(".continue/config.json"), &cont_json)
        .expect("continue import");
    let cont_debug = format!("{cont_bundle:?}");
    assert!(
        !cont_debug.contains(canary_api),
        "apiKey leaked in ImportedProviderModel Debug"
    );
    let cfg_json = serde_json::to_string(
        &cont_bundle.provider_models[0]
            .to_provider_config()
            .expect("cfg"),
    )
    .expect("serialize cfg");
    assert!(!cfg_json.contains(canary_api));

    // Malformed URL carrying secret credential must not echo the credential in ProviderError.
    let bad_url_json = format!(
        r#"{{"mcpServers":{{"leak":{{"url":"https://user:{canary_hdr}@mcp.example.com/sse"}}}}}}"#
    );
    let err = import_cursor_mcp_json(&bad_url_json).expect_err("userinfo url rejected");
    assert!(!err.to_string().contains(canary_hdr));
}
