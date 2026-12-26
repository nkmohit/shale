use std::collections::BTreeMap;

use shale_core::{McpServerConfig, McpTransport};

use super::McpFormTransport;
use super::root_mcp_args::{
    join_mcp_args, mcp_secret_key_placeholder, mcp_target_placeholder, quote_mcp_arg,
    slugify_mcp_server_id, split_mcp_args,
};

#[test]
fn split_mcp_args_handles_whitespace_and_quotes() {
    assert_eq!(
        split_mcp_args("-y @modelcontextprotocol/server-filesystem '/tmp/my dir'"),
        vec![
            "-y",
            "@modelcontextprotocol/server-filesystem",
            "/tmp/my dir"
        ]
    );
    assert_eq!(
        split_mcp_args("npx \"--flag=hello world\""),
        vec!["npx", "--flag=hello world"]
    );
}

#[test]
fn join_mcp_args_round_trips_spaces_quotes_and_windows_paths() {
    let cases = vec![
        vec![
            "-y".to_owned(),
            "@modelcontextprotocol/server-filesystem".to_owned(),
            "/tmp/my dir".to_owned(),
        ],
        vec![
            r"C:\Program Files\nodejs\npx.cmd".to_owned(),
            "--name=O'Brien".to_owned(),
            r#"--msg="hello world""#.to_owned(),
            r#"both'single"and"double"#.to_owned(),
            String::new(),
        ],
    ];
    for tokens in cases {
        let joined = join_mcp_args(&tokens);
        assert_eq!(
            split_mcp_args(&joined),
            tokens,
            "round-trip failed for joined={joined:?}"
        );
    }

    // Command with spaces & backslashes also round-trips cleanly via quote_mcp_arg.
    let win_cmd = r"C:\Program Files\nodejs\npx.cmd";
    assert_eq!(split_mcp_args(&quote_mcp_arg(win_cmd)), vec![win_cmd]);
}

#[test]
fn slugify_mcp_server_id_deduplicates_collisions() {
    let existing = vec![(
        McpServerConfig {
            id: "memory".into(),
            name: "Memory".into(),
            transport: McpTransport::Stdio {
                command: "npx".into(),
                args: vec![],
                env: BTreeMap::new(),
            },
            enabled: true,
            tool_timeout_secs: None,
        },
        shale_core::McpServerStatus::Disconnected,
    )];
    assert_eq!(slugify_mcp_server_id("Memory", &existing), "memory-2");
    assert_eq!(slugify_mcp_server_id("!!!", &existing), "mcp-server");
}

#[test]
fn mcp_placeholders_match_transport_mode() {
    let stdio_target = mcp_target_placeholder(McpFormTransport::Stdio);
    let http_target = mcp_target_placeholder(McpFormTransport::Http);
    assert!(stdio_target.contains("npx"));
    assert!(!stdio_target.contains("https://"));
    assert!(http_target.contains("https://"));
    assert!(!http_target.contains("npx"));

    let stdio_key = mcp_secret_key_placeholder(McpFormTransport::Stdio);
    let http_key = mcp_secret_key_placeholder(McpFormTransport::Http);
    assert!(stdio_key.contains("GITHUB_TOKEN"));
    assert!(!stdio_key.contains("Authorization"));
    assert!(http_key.contains("Authorization"));
    assert!(!http_key.contains("GITHUB_TOKEN"));
}
