mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use shale_core::McpServerStatus;
use shale_mcp::{ClientOptions, McpClient, McpError};
use support::{StdioFixture, eventually, tools};

#[tokio::test]
async fn handshake_skips_banner_paginates_and_answers_server_requests() {
    let fx = StdioFixture::new();
    let config = fx.config("ref", &["--page-size", "2"]);
    let client = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect("connect despite non-JSON startup banner");

    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    assert_eq!(client.server_name().as_deref(), Some("shale-reference"));
    // Page size 2 forces several `tools/list` round trips.
    let names: Vec<String> = client.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(names.len(), tools::tool_specs().len());
    assert!(names.contains(&"read_file".to_owned()));
    assert!(client.tools().iter().all(|t| t.server_id == "ref"));

    // The server sent `ping` and an unsupported `roots/list` request.
    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("response srv-ping-1 ok") && fx.log_contains("response 99 error -32601")
        })
        .await,
        "server requests were not answered: {:?}",
        fx.log_lines()
    );
    // stderr is drained into the diagnostics ring.
    assert!(
        eventually(Duration::from_secs(5), || client
            .diagnostics()
            .iter()
            .any(|l| l.contains("ready on stdio")))
        .await
    );
    client.close().await;
    assert!(client.closed_reason().is_some());
}

#[tokio::test]
async fn string_echoed_response_ids_are_matched() {
    let fx = StdioFixture::new();
    let manager = shale_mcp::McpManager::new();
    manager
        .upsert_server(fx.config("ref", &["--string-ids"]))
        .await;
    manager.connect("ref").await.unwrap();
    let id = manager
        .request_approval(shale_core::ToolCallRecord::pending(
            "ref",
            "fetch",
            json!({"url": "http://x"}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    let out = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert_eq!(out.content, "echo: http://x");
    manager.shutdown().await;
}

#[tokio::test]
async fn tools_list_changed_triggers_refresh() {
    let fx = StdioFixture::new();
    let manager = shale_mcp::McpManager::new();
    manager.upsert_server(fx.config("ref", &[])).await;
    manager.connect("ref").await.unwrap();
    assert!(!manager.tools().iter().any(|t| t.name == "extra_tool"));
    let id = manager
        .request_approval(shale_core::ToolCallRecord::pending(
            "ref",
            "add_tool",
            json!({}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    let out = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert!(!out.is_error);
    assert!(
        eventually(Duration::from_secs(5), || manager
            .tools()
            .iter()
            .any(|t| t.name == "extra_tool"))
        .await,
        "tool list was not refreshed"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn missing_command_and_early_exit_fail_cleanly() {
    let fx = StdioFixture::new();
    let mut config = fx.config("ref", &[]);
    config.transport = shale_core::McpTransport::Stdio {
        command: "definitely-not-a-real-binary-xyz".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    let err = McpClient::connect(&config, ClientOptions::default())
        .await
        .err()
        .expect("must fail");
    assert!(err.to_string().contains("command not found"), "{err}");

    config.transport = shale_core::McpTransport::Stdio {
        command: "true".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    assert!(
        McpClient::connect(&config, ClientOptions::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn unsupported_protocol_version_is_rejected() {
    // A server that answers `initialize` with a version we do not speak.
    let fx = StdioFixture::new();
    let script = r#"read line; printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"1999-01-01","capabilities":{}}}\n'; sleep 1"#;
    let mut config = fx.config("old", &[]);
    config.transport = shale_core::McpTransport::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: BTreeMap::new(),
    };
    let err = McpClient::connect(&config, ClientOptions::default())
        .await
        .err()
        .expect("must fail");
    assert!(matches!(err, McpError::UnsupportedVersion(v) if v == "1999-01-01"));
}

#[tokio::test]
async fn manager_reports_status_and_disconnects() {
    let fx = StdioFixture::new();
    let manager = shale_mcp::McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    assert_eq!(manager.status("fs"), Some(McpServerStatus::Disconnected));
    manager.connect("fs").await.unwrap();
    assert_eq!(
        manager.status("fs"),
        Some(McpServerStatus::Connected {
            tool_count: tools::tool_specs().len()
        })
    );
    assert_eq!(manager.tools().len(), tools::tool_specs().len());

    manager.set_enabled("fs", false).await.unwrap();
    assert_eq!(manager.status("fs"), Some(McpServerStatus::Disconnected));
    assert!(manager.tools().is_empty());
    assert!(
        manager.connect("fs").await.is_err(),
        "disabled server must not connect"
    );

    manager.set_enabled("fs", true).await.unwrap();
    manager.connect("fs").await.unwrap();
    manager.remove_server("fs").await;
    assert!(manager.servers().is_empty());
}

#[tokio::test]
async fn failed_connection_surfaces_error_status() {
    let fx = StdioFixture::new();
    let mut config = fx.config("bad", &[]);
    config.transport = shale_core::McpTransport::Stdio {
        command: "definitely-not-a-real-binary-xyz".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    let manager = shale_mcp::McpManager::new();
    manager.upsert_server(config).await;
    assert!(manager.connect("bad").await.is_err());
    assert!(
        matches!(manager.status("bad"), Some(McpServerStatus::Error(m)) if m.contains("command not found"))
    );
}
