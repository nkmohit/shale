use super::*;

use shale_core::ids::ConversationId;
use shale_core::provider::ModelParams;
use shale_core::tree::Message;
use shale_providers::ChatRequest;
use tokio_util::sync::CancellationToken;

// ===========================================================================
// 3. External App Config Importers (Claude Desktop, Cursor, VS Code, Zed, Continue)
// ===========================================================================

#[test]
fn claude_desktop_import_parses_stdio_servers_and_separates_secret_env_vars() {
    let raw = r#"{
        "mcpServers": {
            "github": {
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-github"],
                "env": {
                    "NODE_ENV": "production",
                    "PWD": "/workspace/demo",
                    "LOG_LEVEL": "info",
                    "GITHUB_PERSONAL_ACCESS_TOKEN": "ghp_claude_secret_token_123",
                    "OPENAI_API_KEY": "sk-claude-secret-key-456",
                    "DATABASE_URL": "postgres://user:pass@db.example.com/app",
                    "CUSTOM_BENIGN_NAME": "sk-sneaky-token-under-benign-key"
                }
            },
            "filesystem": {
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp/work"],
                "disabled": true
            }
        }
    }"#;

    let servers = import_claude_desktop_mcp_json(raw).expect("valid claude config");
    assert_eq!(servers.len(), 2);

    let fs = servers.iter().find(|s| s.id == "filesystem").expect("fs");
    assert!(!fs.enabled);
    assert_eq!(fs.source, ExternalAppKind::ClaudeDesktop);
    assert!(fs.secret_env_vars.is_empty());

    let gh = servers.iter().find(|s| s.id == "github").expect("github");
    assert!(gh.enabled);
    assert_eq!(gh.secret_env_vars.len(), 4);
    assert_eq!(
        gh.secret_env_vars
            .get("GITHUB_PERSONAL_ACCESS_TOKEN")
            .expect("gh token")
            .expose(),
        "ghp_claude_secret_token_123"
    );
    assert!(gh.secret_env_vars.contains_key("OPENAI_API_KEY"));
    assert!(gh.secret_env_vars.contains_key("DATABASE_URL"));
    assert!(gh.secret_env_vars.contains_key("CUSTOM_BENIGN_NAME"));
    assert_eq!(
        gh.keychain_account_for_env("GITHUB_PERSONAL_ACCESS_TOKEN"),
        "mcp:github:env:github-personal-access-token"
    );

    // Non-secret env stays in transport and converted McpServerConfig has zero secrets.
    let ImportedMcpTransport::Stdio { command, args, env } = &gh.transport else {
        panic!("expected stdio transport");
    };
    assert_eq!(command, "npx");
    assert_eq!(args, &["-y", "@modelcontextprotocol/server-github"]);
    assert_eq!(env.get("NODE_ENV").map(String::as_str), Some("production"));
    assert_eq!(env.get("PWD").map(String::as_str), Some("/workspace/demo"));
    assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("info"));
    assert_eq!(env.len(), 3);

    let mcp_cfg = gh.to_mcp_server_config();
    let serialized = serde_json::to_string(&mcp_cfg).expect("serialize McpServerConfig");
    assert!(!serialized.contains("ghp_claude_secret_token_123"));
    assert!(!serialized.contains("sk-claude-secret-key-456"));
    assert!(!serialized.contains("sk-sneaky-token-under-benign-key"));
    assert!(!serialized.contains("postgres://user:pass"));
}

#[test]
fn claude_desktop_import_rejects_malformed_and_http_inputs() {
    let cases = [
        "{not json",
        "[]",
        "{}",
        r#"{"mcpServers": []}"#,
        r#"{"mcpServers": {"bad": "not-an-object"}}"#,
        r#"{"mcpServers": {"bad": {"args": ["-y"]}}}"#,
        r#"{"mcpServers": {"bad": {"command": ""}}}"#,
        r#"{"mcpServers": {"bad": {"command": "npx", "args": [123]}}}"#,
        r#"{"mcpServers": {"bad": {"command": "npx", "env": ["bad"]}}}"#,
        r#"{"mcpServers": {"bad": {"command": "npx\nrm"}}}"#,
        r#"{"mcpServers": {"remote": {"url": "https://mcp.example.com/sse"}}}"#,
    ];
    for raw in cases {
        assert!(
            matches!(
                import_claude_desktop_mcp_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected InvalidConfig for `{raw}`"
        );
    }
}

#[test]
fn cursor_import_parses_stdio_and_http_sse_with_secret_header_isolation() {
    let raw = r#"{
        // Cursor MCP config with JSONC comments and trailing commas
        "mcpServers": {
            "git-local": {
                "command": "uvx",
                "args": ["mcp-server-git", "--repository", "."],
                "env": {
                    "RUST_LOG": "warn",
                    "GIT_TOKEN": "ghp_cursor_git_token",
                },
            },
            "remote-docs": {
                "type": "sse",
                "url": "https://mcp.docs.example.com/sse",
                "headers": {
                    "Authorization": "Bearer cursor_secret_bearer_777",
                    "X-Api-Key": "sk-cursor-hdr-888",
                    "X-Workspace": "platform",
                    "Accept": "text/event-stream",
                },
            },
            "local-http": {
                "url": "http://127.0.0.1:3001/mcp",
            },
        },
    }"#;

    let servers = import_cursor_mcp_json(raw).expect("valid cursor config");
    assert_eq!(servers.len(), 3);

    let remote = servers
        .iter()
        .find(|s| s.id == "remote-docs")
        .expect("remote-docs");
    assert_eq!(remote.source, ExternalAppKind::Cursor);
    assert_eq!(remote.secret_headers.len(), 2);
    assert_eq!(
        remote
            .secret_headers
            .get("Authorization")
            .expect("auth")
            .expose(),
        "Bearer cursor_secret_bearer_777"
    );
    assert_eq!(
        remote.keychain_account_for_header("X-Api-Key"),
        "mcp:remote-docs:header:x-api-key"
    );

    let ImportedMcpTransport::Http {
        url,
        headers,
        protocol_hint,
    } = &remote.transport
    else {
        panic!("expected http transport");
    };
    assert_eq!(url, "https://mcp.docs.example.com/sse");
    assert_eq!(protocol_hint.as_deref(), Some("sse"));
    assert_eq!(headers.len(), 2);
    assert_eq!(
        headers.get("X-Workspace").map(String::as_str),
        Some("platform")
    );

    let converted = remote.to_mcp_server_config();
    assert!(matches!(converted.transport, McpTransport::Http { .. }));
    let serialized = serde_json::to_string(&converted).expect("serialize");
    assert!(!serialized.contains("cursor_secret_bearer_777"));
    assert!(!serialized.contains("sk-cursor-hdr-888"));

    let local_http = servers
        .iter()
        .find(|s| s.id == "local-http")
        .expect("local-http");
    assert!(matches!(
        local_http.transport,
        ImportedMcpTransport::Http { ref url, .. } if url == "http://127.0.0.1:3001/mcp"
    ));
}

#[test]
fn cursor_import_rejects_unsafe_mcp_urls_ssrf_and_query_credentials() {
    let bad_configs = [
        r#"{"mcpServers": {"s": {"url": "http://mcp.remote.example.com/sse"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://169.254.169.254/latest/meta-data"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://metadata.google.internal/sse"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://admin:pass@mcp.example.com/sse"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://mcp.example.com/sse?api_key=leak123"}}}"#,
        r#"{"mcpServers": {"s": {"url": "file:///etc/passwd"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://mcp.example.com/sse", "headers": {"X-Bad": "a\r\nb"}}}}"#,
    ];

    for raw in bad_configs {
        assert!(
            matches!(
                import_cursor_mcp_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected Cursor URL/header rejection for `{raw}`"
        );
    }
}

/// Imported URLs use the same blocklist as the MCP transport (issue #422).
#[test]
fn cursor_import_rejects_every_address_the_mcp_transport_blocks() {
    for host in [
        "100.100.100.200",
        "0.1.2.3",
        "240.0.0.1",
        "[fd00:ec2::254]",
        "[::169.254.169.254]",
        "[::ffff:100.64.0.1]",
        "[64:ff9b::a9fe:a9fe]",
        "[64:ff9b:1::a9fe:a9fe]",
        "[2002:a9fe:a9fe::1]",
        "[2001:0:4136:e378:8000:63bf:3fff:fdd2]",
    ] {
        let raw = format!(r#"{{"mcpServers": {{"s": {{"url": "https://{host}/sse"}}}}}}"#);
        assert!(
            matches!(
                import_cursor_mcp_json(&raw),
                Err(ProviderError::InvalidConfig(ref msg)) if msg.contains("blocked")
            ),
            "expected import to block {host}"
        );
    }
    // LAN servers over https:// stay importable.
    let lan = r#"{"mcpServers": {"s": {"url": "https://192.168.1.50/sse"}}}"#;
    assert_eq!(import_cursor_mcp_json(lan).expect("LAN server").len(), 1);
}

#[test]
fn cursor_import_rejects_unterminated_block_comment() {
    let raw = r#"{"mcpServers": {"s": {"command": "npx"}}} /* truncated"#;
    assert!(matches!(
        import_cursor_mcp_json(raw),
        Err(ProviderError::InvalidConfig(ref msg)) if msg.contains("unterminated /* block comment")
    ));
}

#[test]
fn vscode_import_parses_servers_map_nested_mcp_and_input_placeholders() {
    let vscode_mcp = r#"{
        /* VS Code workspace MCP config */
        "inputs": [
            { "type": "promptString", "id": "gh_token", "password": true }
        ],
        "servers": {
            "github": {
                "type": "stdio",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-github"],
                "env": {
                    "GITHUB_PERSONAL_ACCESS_TOKEN": "${input:gh_token}",
                    "DEBUG": "0",
                }
            },
            "cloud-mcp": {
                "type": "http",
                "url": "https://mcp.cloud.example.com/v1",
                "headers": {
                    "Authorization": "${env:MCP_AUTH_HEADER}",
                    "X-Team": "core",
                }
            }
        }
    }"#;

    let servers = import_vscode_mcp_json(vscode_mcp).expect("valid vscode mcp.json");
    assert_eq!(servers.len(), 2);

    let gh = servers.iter().find(|s| s.id == "github").expect("github");
    assert_eq!(gh.source, ExternalAppKind::VsCode);
    assert!(
        gh.secret_env_vars
            .contains_key("GITHUB_PERSONAL_ACCESS_TOKEN")
    );
    assert!(
        gh.warnings.iter().any(|w| w.contains("placeholder")),
        "expected placeholder warning"
    );

    let cloud = servers
        .iter()
        .find(|s| s.id == "cloud-mcp")
        .expect("cloud-mcp");
    assert!(cloud.secret_headers.contains_key("Authorization"));
    assert!(cloud.warnings.iter().any(|w| w.contains("placeholder")));

    // Nested `mcp.servers` inside VS Code settings.json is also supported.
    let nested = r#"{
        "editor.fontSize": 14,
        "mcp": {
            "servers": {
                "sqlite": {
                    "command": "uvx",
                    "args": ["mcp-server-sqlite", "--db-path", "app.db"]
                }
            }
        }
    }"#;
    let nested_servers = import_vscode_mcp_json(nested).expect("nested vscode settings");
    assert_eq!(nested_servers.len(), 1);
    assert_eq!(nested_servers[0].id, "sqlite");
}

#[test]
fn vscode_import_rejects_malformed_inputs() {
    for raw in [
        "{}",
        r#"{"servers": []}"#,
        r#"{"servers": {"bad": {"type": "websocket", "url": "wss://example.com"}}}"#,
        r#"{"servers": {"bad": {"type": "http"}}}"#,
        "not json at all",
    ] {
        assert!(
            matches!(
                import_vscode_mcp_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected VS Code rejection for `{raw}`"
        );
    }
}

#[test]
fn zed_settings_import_parses_jsonc_context_servers_both_shapes_and_language_models() {
    let raw = r#"{
        // Zed user settings.json with JSONC comments and trailing commas
        "theme": "One Dark",
        "context_servers": {
            "nested-server": {
                "command": {
                    "path": "/usr/local/bin/mcp-postgres",
                    "args": ["--readonly"],
                    "env": {
                        "DATABASE_URL": "postgres://admin:zedpass@localhost/prod",
                        "RUST_LOG": "info",
                    },
                },
            },
            "flat-server": {
                "source": "custom",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-memory"],
                "enabled": false,
            },
            "remote-zed-mcp": {
                "url": "https://mcp.zed.example.com/v1",
                "headers": {
                    "Authorization": "Bearer zed_mcp_tok_999",
                    "X-Client": "zed",
                },
            },
        },
        "language_models": {
            "openai_compatible": {
                "Groq Fast": {
                    "api_url": "https://api.groq.com/openai/v1",
                    "api_key": "gsk_zed_secret_key_123",
                    "available_models": [
                        { "name": "llama-3.3-70b-versatile", "display_name": "Llama 3.3 70B" },
                        { "name": "qwen-qwq-32b" },
                    ],
                },
            },
            "ollama": {
                "api_url": "http://127.0.0.1:11434",
                "available_models": [
                    { "name": "qwen2.5-coder:14b" },
                ],
            },
        },
    }"#;

    let imported = import_zed_settings_json(raw).expect("valid zed settings");
    assert_eq!(imported.mcp_servers.len(), 3);
    assert_eq!(imported.provider_models.len(), 3);

    let nested = imported
        .mcp_servers
        .iter()
        .find(|s| s.id == "nested-server")
        .expect("nested-server");
    assert_eq!(nested.source, ExternalAppKind::Zed);
    assert!(nested.secret_env_vars.contains_key("DATABASE_URL"));
    assert!(matches!(
        &nested.transport,
        ImportedMcpTransport::Stdio { command, args, env }
            if command == "/usr/local/bin/mcp-postgres"
                && args == &["--readonly"]
                && env.get("RUST_LOG").map(String::as_str) == Some("info")
                && !env.contains_key("DATABASE_URL")
    ));

    let flat = imported
        .mcp_servers
        .iter()
        .find(|s| s.id == "flat-server")
        .expect("flat-server");
    assert!(!flat.enabled);

    let remote = imported
        .mcp_servers
        .iter()
        .find(|s| s.id == "remote-zed-mcp")
        .expect("remote-zed-mcp");
    assert!(remote.secret_headers.contains_key("Authorization"));

    let groq_model = imported
        .provider_models
        .iter()
        .find(|m| m.model_id == "llama-3.3-70b-versatile")
        .expect("groq model");
    assert_eq!(groq_model.preset_id.as_deref(), Some("groq"));
    assert_eq!(groq_model.keychain_account, "provider:groq");
    assert_eq!(
        groq_model.api_key.as_ref().expect("api key").expose(),
        "gsk_zed_secret_key_123"
    );
    let provider_cfg = groq_model.to_provider_config().expect("provider config");
    assert_eq!(provider_cfg.base_url, "https://api.groq.com/openai/v1");
    assert!(
        !serde_json::to_string(&provider_cfg)
            .expect("json")
            .contains("gsk_zed_secret_key_123")
    );

    let ollama_model = imported
        .provider_models
        .iter()
        .find(|m| m.model_id == "qwen2.5-coder:14b")
        .expect("ollama model");
    assert_eq!(ollama_model.provider_kind, ProviderKind::Ollama);
    assert_eq!(ollama_model.preset_id.as_deref(), Some("ollama"));
}

#[test]
fn zed_settings_import_rejects_malformed_context_servers_and_unsafe_provider_urls() {
    let cases = [
        r#"{"context_servers": []}"#,
        r#"{"context_servers": {"bad": {"command": {"args": []}}}}"#,
        r#"{"language_models": []}"#,
        r#"{"language_models": {"openai_compatible": {"bad": {"api_url": "http://api.example.com/v1", "available_models": [{"name": "m"}]}}}}"#,
        r#"{"language_models": {"openai_compatible": {"ssrf": {"api_url": "https://169.254.169.254/v1", "available_models": [{"name": "m"}]}}}}"#,
    ];
    for raw in cases {
        assert!(
            matches!(
                import_zed_settings_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected Zed rejection for `{raw}`"
        );
    }
}

/// Zed documents `api_url` without a version segment. An imported provider must
/// still send chat to the versioned path, which a model list alone cannot show
/// because it falls back to the built-in catalog on any error.
#[tokio::test]
async fn zed_versionless_api_urls_import_into_providers_that_can_chat() {
    const ANTHROPIC_SSE: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    const GEMINI_SSE: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}],\"role\":\"model\"},\"finishReason\":\"STOP\"}]}\n\n";

    let sse = |body: &'static str| async move {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(body))
            .expect("sse response")
    };
    let app = Router::new()
        .route("/v1/messages", post(move || sse(ANTHROPIC_SSE)))
        .route(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            post(move || sse(GEMINI_SSE)),
        );
    let base = spawn_mock(app).await;

    let settings = json!({
        "language_models": {
            "anthropic": { "api_url": base },
            "google": { "api_url": base }
        }
    });
    let imported = import_zed_settings_json(&settings.to_string()).expect("valid zed settings");
    assert_eq!(imported.provider_models.len(), 2);

    for entry in &imported.provider_models {
        let model = match entry.provider_kind {
            ProviderKind::Anthropic => "claude-sonnet-4-5",
            ProviderKind::Google => "gemini-2.5-pro",
            other => panic!("unexpected provider kind {other:?}"),
        };
        let config = entry.to_provider_config().expect("provider config");
        let provider =
            build_provider(&config, Some(SecretKey::new("test-key"))).expect("build provider");
        let prompt = Message::user(ConversationId::new(), None, "hi");
        let request = ChatRequest::new(model, vec![prompt], ModelParams::default());
        if let Err(err) = provider
            .stream_chat(request, CancellationToken::new())
            .await
        {
            panic!("{:?} chat failed: {err}", entry.provider_kind);
        }
    }
}

#[test]
fn continue_config_import_maps_providers_to_presets_and_isolates_api_keys() {
    let raw = r#"{
        "models": [
            {
                "title": "Groq Fast",
                "provider": "groq",
                "model": "llama-3.3-70b-versatile",
                "apiKey": "gsk_continue_secret_111"
            },
            {
                "title": "Claude Sonnet 4",
                "provider": "anthropic",
                "model": "claude-sonnet-4-20250514",
                "apiKey": "sk-ant-continue-222"
            },
            {
                "title": "Gemini 2.5 Pro",
                "provider": "gemini",
                "model": "gemini-2.5-pro",
                "apiKey": "AIzaContinueKey333"
            },
            {
                "title": "Local Ollama",
                "provider": "ollama",
                "model": "qwen2.5-coder:14b",
                "apiBase": "http://127.0.0.1:11434"
            },
            {
                "title": "Together via OpenAI Compat",
                "provider": "openai",
                "model": "deepseek-ai/DeepSeek-R1",
                "apiBase": "https://api.together.xyz/v1",
                "apiKey": "together_secret_444"
            },
            {
                "title": "llama.cpp local",
                "provider": "llama.cpp",
                "model": "default"
            },
            {
                "title": "Custom Vendor",
                "provider": "acme-llm",
                "model": "acme-v1",
                "apiBase": "https://api.acme.example.com/v1",
                "apiKey": "acme_secret_555"
            }
        ]
    }"#;

    let models = import_continue_config_json(raw).expect("valid continue config");
    assert_eq!(models.len(), 7);

    // Groq
    assert_eq!(models[0].preset_id.as_deref(), Some("groq"));
    assert_eq!(models[0].provider_kind, ProviderKind::OpenAiCompatible);
    assert_eq!(
        models[0].base_url.as_deref(),
        Some("https://api.groq.com/openai/v1")
    );
    assert_eq!(
        models[0].api_key.as_ref().expect("key").expose(),
        "gsk_continue_secret_111"
    );

    // Anthropic
    assert_eq!(models[1].provider_kind, ProviderKind::Anthropic);
    assert_eq!(models[1].keychain_account, "provider:anthropic");
    assert!(models[1].preset_id.is_none());

    // Gemini
    assert_eq!(models[2].provider_kind, ProviderKind::Google);
    assert_eq!(models[2].keychain_account, "provider:google");

    // Ollama
    assert_eq!(models[3].provider_kind, ProviderKind::Ollama);
    assert_eq!(models[3].preset_id.as_deref(), Some("ollama"));
    assert!(models[3].api_key.is_none());

    // OpenAI compat matched to Together by URL
    assert_eq!(models[4].preset_id.as_deref(), Some("together"));
    assert_eq!(models[4].keychain_account, "provider:together");

    // llama.cpp alias
    assert_eq!(models[5].preset_id.as_deref(), Some("llamacpp"));
    assert_eq!(
        models[5].base_url.as_deref(),
        Some("http://127.0.0.1:8080/v1")
    );

    // Unrecognized custom vendor warns gracefully and still builds a valid ProviderConfig
    assert_eq!(models[6].provider_kind, ProviderKind::OpenAiCompatible);
    assert!(!models[6].warnings.is_empty());
    for entry in &models {
        let cfg = entry.to_provider_config().expect("provider config");
        let serialized = serde_json::to_string(&cfg).expect("serialize");
        assert!(!serialized.contains("gsk_continue_secret_111"));
        assert!(!serialized.contains("sk-ant-continue-222"));
        assert!(!serialized.contains("AIzaContinueKey333"));
        assert!(!serialized.contains("together_secret_444"));
        assert!(!serialized.contains("acme_secret_555"));
        assert!(build_provider(&cfg, entry.api_key.clone()).is_ok());
    }
}

#[test]
fn continue_config_import_rejects_malformed_models_and_unsafe_api_base() {
    let cases = [
        "{}",
        r#"{"models": {}}"#,
        r#"{"models": ["not-an-object"]}"#,
        r#"{"models": [{"model": "gpt-4o"}]}"#,
        r#"{"models": [{"provider": "openai"}]}"#,
        r#"{"models": [{"provider": "openai", "model": "gpt-4o", "apiBase": "http://api.example.com/v1"}]}"#,
        r#"{"models": [{"provider": "openai", "model": "gpt-4o", "apiBase": "https://169.254.169.254/v1"}]}"#,
    ];
    for raw in cases {
        assert!(
            matches!(
                import_continue_config_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected Continue rejection for `{raw}`"
        );
    }
}

/// One refused URL must not discard the other servers in the file.
#[test]
fn refused_mcp_url_skips_only_that_server_with_a_warning() {
    let servers = r#"{
        "local": {"command": "npx", "args": ["server"]},
        "tailnet": {"url": "https://100.101.102.103/mcp"},
        "remote": {"url": "https://mcp.example.com/mcp"}
    }"#;
    for (path, key) in [
        (".cursor/mcp.json", "mcpServers"),
        (".vscode/mcp.json", "servers"),
        ("zed/settings.json", "context_servers"),
    ] {
        let raw = format!(r#"{{"{key}": {servers}}}"#);
        let imported = detect_and_import_external_config(Some(path), &raw).expect(path);
        let mut names: Vec<_> = imported.mcp_servers.iter().map(|s| &*s.name).collect();
        names.sort_unstable();
        assert_eq!(names, ["local", "remote"], "{path}");
        assert_eq!(imported.warnings.len(), 1, "{path}");
        let warning = &imported.warnings[0];
        assert!(
            warning.starts_with("Skipped MCP server `tailnet`: URL targets a blocked"),
            "{path}: {warning}"
        );
    }
}
