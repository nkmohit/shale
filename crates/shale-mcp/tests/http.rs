#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;
use shale_core::{ToolApprovalState, ToolCallRecord};
use shale_mcp::{ClientOptions, McpClient, McpError, McpManager};
use support::http_server::TestHttpServer;
use support::{StdioFixture, eventually, http_config};

#[tokio::test]
async fn streamable_http_json_sse_session_and_delete_on_disconnect() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = McpManager::new();
    manager
        .upsert_server(http_config("http-ref", &server.url(), BTreeMap::new()))
        .await;
    manager.connect("http-ref").await.unwrap();

    // `tools/list` returned JSON and populated tool specs.
    let tools = manager.tools();
    assert!(tools.iter().any(|t| t.name == "read_file"));
    assert!(tools.iter().any(|t| t.name == "fetch"));
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 1);

    // `notifications/initialized` carried the negotiated protocol version and
    // received 202 Accepted.
    assert!(
        server
            .state
            .log_contains("notification notifications/initialized proto=2025-03-26"),
        "log: {:?}",
        server.state.log_lines()
    );

    // Execute `tools/call` over SSE (with embedded notification + server ping).
    let rec = ToolCallRecord::pending("http-ref", "read_file", json!({"path": "hello.txt"}));
    let id = manager.request_approval(rec).unwrap();
    let exec = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(5)).await }
    });
    manager.approve(id).unwrap();
    let finished = exec.await.unwrap().unwrap();
    assert_eq!(finished.approval, ToolApprovalState::Approved);
    let output = finished.output.expect("output");
    assert!(!output.is_error);
    assert_eq!(output.content, "hello from the sandbox");

    // Client answered the embedded server->client `ping` request inside the SSE stream.
    assert!(
        eventually(Duration::from_secs(5), || {
            server.state.log_contains("client-response http-ping-1")
        })
        .await,
        "embedded ping not answered: {:?}",
        server.state.log_lines()
    );

    // Disconnect sends DELETE with Mcp-Session-Id.
    manager.disconnect("http-ref").await;
    assert!(
        eventually(Duration::from_secs(5), || {
            server.state.log_contains("DELETE session=sess-1")
        })
        .await,
        "DELETE not sent: {:?}",
        server.state.log_lines()
    );
}

#[tokio::test]
async fn streamable_http_reinitializes_once_on_404_expired_session() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = McpManager::new();
    manager
        .upsert_server(http_config("http-ref", &server.url(), BTreeMap::new()))
        .await;
    manager.connect("http-ref").await.unwrap();
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 1);

    // Expire server-side session so next request receives 404.
    server.expire_sessions();

    let rec = ToolCallRecord::pending("http-ref", "fetch", json!({"url": "https://shale.local"}));
    let id = manager.request_approval(rec).unwrap();
    let exec = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(5)).await }
    });
    manager.approve(id).unwrap();
    let finished = exec.await.unwrap().unwrap();
    let output = finished.output.expect("output");
    assert!(!output.is_error, "expected recovery after 404: {output:?}");
    assert_eq!(output.content, "echo: https://shale.local");
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 2);
    assert!(
        server
            .state
            .log_contains("tools/call rejected: unknown session")
    );

    // Disconnect sends DELETE for the new session (`sess-2`).
    manager.disconnect("http-ref").await;
    assert!(
        eventually(Duration::from_secs(5), || {
            server.state.log_contains("DELETE session=sess-2")
        })
        .await,
        "log: {:?}",
        server.state.log_lines()
    );
}

#[tokio::test]
async fn streamable_http_enforces_auth_no_redirects_and_body_cap() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), Some("Bearer secret-token")).await;

    // Missing Authorization header -> Unauthorized error.
    let err = McpClient::connect(
        &http_config("auth", &server.url(), BTreeMap::new()),
        ClientOptions::default(),
    )
    .await
    .expect_err("must reject unauthenticated client");
    assert!(matches!(err, McpError::Unauthorized), "got {err:?}");

    // Valid Authorization header succeeds.
    let headers = BTreeMap::from([("Authorization".to_owned(), "Bearer secret-token".to_owned())]);
    let manager = McpManager::new();
    manager
        .upsert_server(http_config("auth", &server.url(), headers.clone()))
        .await;
    manager.connect("auth").await.unwrap();

    // Oversized HTTP response (> 4 MiB) is rejected and surfaced as an error output.
    let id = manager
        .request_approval(ToolCallRecord::pending("auth", "huge_body", json!({})))
        .unwrap();
    manager.approve(id).unwrap();
    let out = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert!(out.is_error);
    assert!(
        out.content.contains("limit") || out.content.contains("exceeds"),
        "unexpected content: {}",
        out.content
    );
    manager.shutdown().await;

    // Redirects are NEVER followed (auth headers cannot leak across redirects).
    let redirect_err = McpClient::connect(
        &http_config("redir", &server.redirect_url(), headers),
        ClientOptions::default(),
    )
    .await
    .expect_err("redirect must fail");
    assert!(
        matches!(redirect_err, McpError::Protocol(ref m) if m.contains("307")),
        "got {redirect_err:?}"
    );
    assert_eq!(server.state.redirect_target_hits.load(Ordering::SeqCst), 0);
}
