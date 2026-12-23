use super::*;

// ---------------------------------------------------------------------------
// Continue `config.yaml`, `.continue/mcpServers/*.yaml`, and MCP servers from
// the deprecated `config.json` (#456)
// ---------------------------------------------------------------------------

const CONFIG_YAML: &str = r#"
name: Local Assistant
version: 1.0.0
schema: v1
models:
  - name: GPT-4o
    provider: openai
    model: gpt-4o
    apiKey: sk-continue-yaml-111
    roles: [chat, edit]
mcpServers:
  - name: GitHub Tools
    command: npx
    args:
      - "-y"
      - "@modelcontextprotocol/server-github"
    env:
      GITHUB_TOKEN: ghp_continue_yaml_222
      LOG_LEVEL: debug
"#;

#[test]
fn continue_yaml_imports_one_model_and_one_mcp_server() {
    // With the real path, with a path that says nothing, and with no path.
    for hint in [
        Some("/home/alice/.continue/config.yaml"),
        Some("/tmp/exported.yaml"),
        None,
    ] {
        let imported =
            detect_and_import_external_config(hint, CONFIG_YAML).expect("valid config.yaml");
        assert_eq!(imported.source, ExternalAppKind::Continue);
        assert!(imported.all_warnings().is_empty());

        assert_eq!(imported.provider_models.len(), 1);
        let model = &imported.provider_models[0];
        assert_eq!(model.title, "GPT-4o");
        assert_eq!(model.model_id, "gpt-4o");
        assert_eq!(model.provider_kind, ProviderKind::OpenAi);
        assert_eq!(
            model.api_key.as_ref().map(SecretKey::expose),
            Some("sk-continue-yaml-111")
        );

        assert_eq!(imported.mcp_servers.len(), 1);
        let server = &imported.mcp_servers[0];
        assert_eq!(server.id, "github-tools");
        assert_eq!(server.source, ExternalAppKind::Continue);
        assert!(server.enabled);
        let ImportedMcpTransport::Stdio { command, args, env } = &server.transport else {
            panic!("expected stdio transport");
        };
        assert_eq!(command, "npx");
        assert_eq!(args, &["-y", "@modelcontextprotocol/server-github"]);
        assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("debug"));
        assert!(!env.contains_key("GITHUB_TOKEN"));
        assert_eq!(
            server.secret_env_vars["GITHUB_TOKEN"].expose(),
            "ghp_continue_yaml_222"
        );

        let debug = format!("{imported:?}");
        assert!(!debug.contains("sk-continue-yaml-111"));
        assert!(!debug.contains("ghp_continue_yaml_222"));
    }
}

#[test]
fn continue_mcp_servers_yaml_file_imports_without_models() {
    let imported = detect_and_import_external_config(
        Some(r"C:\Users\alice\.continue\mcpServers\sqlite.yaml"),
        "name: SQLite\nschema: v1\nmcpServers:\n  - name: SQLite\n    command: uvx\n    args: [mcp-server-sqlite]\n    env:\n",
    )
    .expect("valid MCP block file");
    assert!(imported.provider_models.is_empty());
    assert_eq!(imported.mcp_servers.len(), 1);
    assert_eq!(imported.mcp_servers[0].id, "sqlite");
}

#[test]
fn continue_json_imports_legacy_experimental_mcp_servers_with_models() {
    let raw = r#"{
        "models": [{"title": "Local", "provider": "ollama", "model": "qwen3"}],
        "experimental": {
            "modelContextProtocolServers": [
                {"transport": {"type": "stdio", "command": "uvx", "args": ["mcp-server-git"]}},
                {"transport": {"type": "websocket", "url": "wss://example.com/mcp"}}
            ]
        }
    }"#;
    let imported = detect_and_import_external_config(Some("~/.continue/config.json"), raw)
        .expect("valid config.json");
    assert_eq!(imported.provider_models.len(), 1);
    assert_eq!(imported.mcp_servers.len(), 1);
    assert_eq!(imported.mcp_servers[0].name, "Continue MCP 1");
    // The unsupported server is reported, and does not block everything else.
    assert_eq!(imported.warnings.len(), 1);
    assert!(imported.warnings[0].contains("websocket"));
}

#[test]
fn continue_secret_templates_are_left_unset_with_a_warning() {
    let raw = r#"
models:
  - name: Claude
    provider: anthropic
    model: claude-sonnet-4-5
    apiKey: ${{ secrets.ANTHROPIC_API_KEY }}
mcpServers:
  - name: search
    command: npx
    env:
      BRAVE_API_KEY: ${{ secrets.BRAVE_API_KEY }}
      REGION: eu
  - name: remote
    type: streamable-http
    url: https://mcp.example.com/mcp
    requestOptions:
      headers:
        Authorization: Bearer ${{ secrets.REMOTE_TOKEN }}
        X-Team: core
  - name: bearer
    url: https://bearer.example.com/mcp
    apiKey: ${{ secrets.BEARER }}
  - name: positional
    command: npx
    args: ["--api-key", "${{ secrets.POSITIONAL }}", "--verbose"]
  - name: templated-url
    url: https://example.com/${{ secrets.PATH_KEY }}/mcp
"#;
    let imported = import_continue_config(raw).expect("templates are not fatal");

    assert!(imported.provider_models[0].api_key.is_none());
    assert!(imported.provider_models[0].warnings[0].contains("apiKey"));

    let ids: Vec<_> = imported.mcp_servers.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["search", "remote", "bearer", "positional"]);
    assert_eq!(imported.warnings.len(), 1);
    assert!(imported.warnings[0].contains("templated-url"));

    let search = &imported.mcp_servers[0];
    assert!(search.secret_env_vars.is_empty());
    assert!(search.warnings.iter().any(|w| w.contains("BRAVE_API_KEY")));
    let ImportedMcpTransport::Stdio { env, .. } = &search.transport else {
        panic!("expected stdio transport");
    };
    assert_eq!(env.get("REGION").map(String::as_str), Some("eu"));

    let remote = &imported.mcp_servers[1];
    assert!(remote.secret_headers.is_empty());
    assert!(remote.warnings.iter().any(|w| w.contains("Authorization")));
    let ImportedMcpTransport::Http { headers, .. } = &remote.transport else {
        panic!("expected HTTP transport");
    };
    assert_eq!(headers.get("X-Team").map(String::as_str), Some("core"));

    assert!(imported.mcp_servers[2].secret_headers.is_empty());
    assert!(imported.mcp_servers[2].warnings[0].contains("apiKey"));

    // Removing one argument would shift the others, so the server is kept
    // intact but must not be launched.
    let positional = &imported.mcp_servers[3];
    assert!(!positional.enabled);
    assert!(positional.warnings[0].contains("args"));

    for server in &imported.mcp_servers {
        assert!(
            server
                .secret_env_vars
                .values()
                .chain(server.secret_headers.values())
                .all(|secret| !secret.expose().contains("${{"))
        );
    }
}

#[test]
fn continue_http_credentials_are_isolated_as_secret_headers() {
    let raw = r#"
mcpServers:
  - name: remote
    type: sse
    url: https://mcp.example.com/sse
    apiKey: continue-bearer-333
    requestOptions:
      headers:
        authorization: Bearer replaced
        X-Api-Key: continue-header-444
"#;
    let imported = import_continue_config(raw).expect("valid HTTP server");
    let secrets = &imported.mcp_servers[0].secret_headers;
    assert_eq!(secrets.len(), 2);
    assert_eq!(
        secrets["Authorization"].expose(),
        "Bearer continue-bearer-333"
    );
    assert_eq!(secrets["X-Api-Key"].expose(), "continue-header-444");
}

#[test]
fn continue_hub_blocks_are_skipped_and_repeated_names_stay_distinct() {
    let raw = r#"
models:
  - uses: anthropic/claude-sonnet
    with:
      ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
mcpServers:
  - uses: continuedev/playwright
  - {name: git, command: uvx, args: [first]}
  - {name: git-2, command: uvx, args: [second]}
  - {name: git, command: uvx, args: [third]}
"#;
    let imported = import_continue_config(raw).expect("hub blocks are not fatal");
    assert!(imported.provider_models.is_empty());
    assert_eq!(imported.warnings.len(), 2);
    let ids: Vec<_> = imported.mcp_servers.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["git", "git-2", "git-3"]);
}

#[test]
fn continue_import_rejects_unusable_or_unsafe_input() {
    for raw in [
        "",
        "just text",
        "name: Empty\nschema: v1\n",
        "models: {}\n",
        "mcpServers: 5\n",
        "models:\n  - name: missing provider\n    model: x\n",
        "mcpServers:\n  - name: meta\n    url: http://169.254.169.254/mcp\n",
        "models: [unclosed\n",
    ] {
        assert!(
            matches!(
                import_continue_config(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected rejection for `{raw}`"
        );
    }
}

#[test]
fn continue_import_handles_thousands_of_repeated_names_quickly() {
    // Comparing every ID with every other one would take minutes here.
    let entries = vec![r#"{"name":"a","command":"x"}"#; 50_000].join(",");
    let imported = import_continue_config(&format!(r#"{{"mcpServers":[{entries}]}}"#))
        .expect("repeated names are allowed");
    assert_eq!(imported.mcp_servers.len(), 50_000);
    assert_eq!(imported.mcp_servers[49_999].id, "a-50000");
}
