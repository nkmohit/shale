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
        assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);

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
        // The user turns an imported server on; it must not run at the next launch.
        assert!(!server.enabled);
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
    cwd: tools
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
  - name: ${{ inputs.SERVER_NAME }}
    command: npx
"#;
    let imported = detect_and_import_external_config(None, raw).expect("templates are not fatal");

    assert!(imported.provider_models[0].api_key.is_none());
    let ids: Vec<_> = imported.mcp_servers.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["search", "remote", "bearer", "continue-mcp-6"]);

    // One complete list for the user, which names settings but never a reference.
    for expected in [
        "Skipped MCP server `positional`: `command` or `args`",
        "Skipped MCP server `templated-url`: `url`",
        "MCP server `search`: `cwd`",
        "MCP server `search`: env `BRAVE_API_KEY` left unset",
        "MCP server `remote`: header `Authorization` left unset",
        "MCP server `bearer`: header `Authorization` left unset",
        "Model `Claude`: `apiKey` is an unresolved placeholder",
    ] {
        assert!(
            imported.warnings.iter().any(|w| w.starts_with(expected)),
            "{expected}: {:?}",
            imported.warnings
        );
    }
    assert_eq!(imported.warnings.len(), 7, "{:?}", imported.warnings);
    let shown = format!("{imported:?}");
    assert!(
        !shown.contains("${{") && !shown.contains("secrets."),
        "{shown}"
    );

    // The names tell the store that a value entered later belongs to the same server.
    assert_eq!(imported.mcp_servers[0].unset_names, ["BRAVE_API_KEY"]);
    assert_eq!(imported.mcp_servers[1].unset_names, ["Authorization"]);
    assert_eq!(imported.mcp_servers[2].unset_names, ["Authorization"]);

    let ImportedMcpTransport::Stdio { env, .. } = &imported.mcp_servers[0].transport else {
        panic!("expected stdio transport");
    };
    assert_eq!(env.get("REGION").map(String::as_str), Some("eu"));
    let ImportedMcpTransport::Http { headers, .. } = &imported.mcp_servers[1].transport else {
        panic!("expected HTTP transport");
    };
    assert_eq!(headers.get("X-Team").map(String::as_str), Some("core"));
    for server in &imported.mcp_servers {
        assert!(server.secret_env_vars.is_empty() && server.secret_headers.is_empty());
        assert!(!server.enabled);
    }
}

#[test]
fn continue_model_with_an_unusable_address_never_gets_the_public_one() {
    // `api_base` is never read when `apiBase` holds a value, and null means "not set".
    for (provider, address) in [
        ("openai", "apiBase: ${{ secrets.GATEWAY_URL }}"),
        ("openai", "apiBase: \"${GATEWAY_URL}\""),
        ("openai", "apiBase: $env:GATEWAY_URL"),
        ("openai", "apiBase: https://${{ inputs.HOST }}/v1"),
        ("openai", "api_base: ${{ secrets.GATEWAY_URL }}"),
        (
            "openai",
            "apiBase: null\n    api_base: ${{ secrets.GATEWAY_URL }}",
        ),
        ("openai", "apiBase: {{ secrets.GATEWAY_URL }}"),
        ("openai", "apiBase: [https://gateway.example.com]"),
        ("openai", "apiBase: 5"),
        ("anthropic", "apiBase: ${{ secrets.GATEWAY_URL }}"),
        ("groq", "apiBase: ${{ secrets.GATEWAY_URL }}"),
        ("azure", "apiBase: ${{ secrets.GATEWAY_URL }}"),
        ("azure", "apiBase:"),
    ] {
        let raw = format!(
            "models:\n  - name: Gateway\n    provider: {provider}\n    model: m\n    apiKey: corp-gateway-key\n    {address}\n"
        );
        let error = match import_continue_config(&raw) {
            Err(ProviderError::InvalidConfig(error)) => error,
            other => panic!("{provider}, {address}: {other:?}"),
        };
        assert!(!error.contains("corp-gateway-key"), "{error}");
        assert!(!error.contains("GATEWAY_URL"), "{error}");

        // Next to a usable model, only the bad one is left out.
        let raw = format!("{raw}  - {{name: Good, provider: mistral, model: m}}\n");
        if let Ok(imported) = import_continue_config(&raw) {
            assert_eq!(imported.provider_models.len(), 1, "{address}");
            assert_eq!(imported.provider_models[0].title, "Good");
            assert_eq!(imported.warnings.len(), 1, "{:?}", imported.warnings);
        } else {
            // Only a value that is not valid YAML may reject the whole file.
            assert!(address.contains(": {{"), "{address}");
        }
    }
}

#[test]
fn continue_models_without_the_chat_role_are_skipped() {
    let raw = r#"
models:
  - {name: Chat, provider: openai, model: gpt-4o, apiKey: chat-key, roles: [chat, edit]}
  - {name: Default, provider: openai, model: gpt-4o-mini}
  - {name: Embedder, provider: openai, model: text-embedding-3-small, apiKey: embed-key, roles: [embed]}
  - {name: Reranker, provider: voyage, model: rerank-2, roles: [rerank]}
"#;
    let imported = import_continue_config(raw).expect("chat models");
    let titles: Vec<_> = imported.provider_models.iter().map(|m| &m.title).collect();
    assert_eq!(titles, ["Chat", "Default"]);
    assert_eq!(imported.warnings.len(), 2);
    assert!(imported.warnings.iter().all(|w| w.contains("`roles`")));
}

#[test]
fn continue_file_is_recognized_below_a_folder_named_after_another_app() {
    for path in [
        "/src/vscode-tools/.continue/config.yaml",
        "/src/claude/.continue/mcpServers/tools.yaml",
        r"C:\src\zed\.continue\config.yaml",
    ] {
        let imported = detect_and_import_external_config(Some(path), CONFIG_YAML).expect(path);
        assert_eq!(imported.source, ExternalAppKind::Continue, "{path}");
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
    // The legacy transport is reported by the shared rules.
    assert!(imported.mcp_servers[0].warnings[0].contains("legacy SSE"));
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
fn continue_import_limits_entries_and_long_names() {
    let entries = |count: usize| vec![r#"{"name":"a","command":"x"}"#; count].join(",");
    let imported = import_continue_config(&format!(r#"{{"mcpServers":[{}]}}"#, entries(500)))
        .expect("repeated names are allowed");
    assert_eq!(imported.mcp_servers.len(), 500);
    assert_eq!(imported.mcp_servers[499].id, "a-500");

    let models = vec![r#"{"provider":"openai","model":"m"}"#; 501].join(",");
    for raw in [
        format!(r#"{{"mcpServers":[{}]}}"#, entries(501)),
        format!(r#"{{"models":[{models}]}}"#),
        // Together, the two server lists are over the limit.
        format!(
            r#"{{"mcpServers":[{}],"experimental":{{"modelContextProtocolServers":[{}]}}}}"#,
            entries(300),
            entries(300)
        ),
    ] {
        let error = import_continue_config(&raw).expect_err("too many entries");
        assert!(error.to_string().contains("more than 500"), "{error}");
    }

    let long = "n".repeat(100_000);
    let imported = import_continue_config(&format!(
        "models:\n  - {{name: {long}, provider: openai, model: m}}\n  - {{provider: {long}, model: m}}\nmcpServers:\n  - {{name: {long}, command: x}}\n"
    ))
    .expect("long names are shortened");
    assert_eq!(imported.provider_models[0].title.len(), 120);
    assert_eq!(imported.mcp_servers[0].name.len(), 120);
    assert!(format!("{:?}", imported.warnings).len() < 1_000);
}
