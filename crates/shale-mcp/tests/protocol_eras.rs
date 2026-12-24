//! Era detection and version negotiation against modern (`2026-07-28`),
//! legacy (`initialize`) and dual-era servers. See issue #474.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use shale_core::{McpServerConfig, ToolCallOutput, ToolCallRecord};
use shale_mcp::{ClientOptions, McpClient, McpError, McpManager};
use support::http_server::TestHttpServer;
use support::modern_http_server::ModernHttpServer;
use support::{StdioFixture, eventually, http_config, tools};

const MODERN: &str = "2026-07-28";

fn count(fx: &StdioFixture, needle: &str) -> usize {
    fx.log_lines().iter().filter(|l| l.contains(needle)).count()
}

async fn connected_manager(config: McpServerConfig) -> McpManager {
    let id = config.id.clone();
    let manager = McpManager::new();
    manager.upsert_server(config).await;
    manager.connect(&id).await.expect("connect");
    manager
}

async fn call(
    manager: &McpManager,
    tool: &str,
    arguments: Value,
    timeout: Duration,
) -> ToolCallOutput {
    let id = manager
        .request_approval(ToolCallRecord::pending("srv", tool, arguments))
        .unwrap();
    manager.approve(id).unwrap();
    manager
        .await_and_execute(id, timeout)
        .await
        .unwrap()
        .output
        .unwrap()
}

const LONG: Duration = Duration::from_secs(10);

// ---- stdio ----------------------------------------------------------------

#[tokio::test]
async fn stdio_modern_only_server_works_without_a_handshake() {
    let fx = StdioFixture::new();
    let config = fx.config("srv", &["--era", "modern", "--page-size", "2"]);
    let client = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect("connect to a modern-only server");
    assert_eq!(client.protocol_version().as_deref(), Some(MODERN));
    assert_eq!(
        client.server_name().as_deref(),
        Some("shale-reference-modern")
    );
    assert!(client.has_tool("read_file"));
    client.close().await;

    let manager = connected_manager(config).await;
    let out = call(&manager, "read_file", json!({"path": "hello.txt"}), LONG).await;
    assert_eq!(out.content, "hello from the sandbox");
    // A timed-out request is still cancelled with a notification over stdio.
    let out = call(
        &manager,
        "sleep",
        json!({"ms": 20_000}),
        Duration::from_millis(200),
    )
    .await;
    assert!(out.is_error);
    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("notification notifications/cancelled timeout")
        })
        .await,
        "{:?}",
        fx.log_lines()
    );
    manager.shutdown().await;
    assert!(
        !fx.log_contains("rejected legacy") && !fx.log_contains("notifications/initialized"),
        "{:?}",
        fx.log_lines()
    );
}

#[tokio::test]
async fn stdio_legacy_server_falls_back_to_initialize() {
    let fx = StdioFixture::new();
    let client = McpClient::connect(&fx.config("srv", &[]), ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    assert_eq!(client.tools().len(), tools::tool_specs().len());
    client.close().await;
    assert!(fx.log_contains("request before initialize: server/discover"));
    assert!(fx.log_contains("requested version 2025-11-25"));
}

#[tokio::test]
async fn stdio_legacy_server_that_ignores_the_probe_still_connects() {
    let fx = StdioFixture::new();
    let options = ClientOptions {
        probe_timeout: Duration::from_millis(200),
        ..ClientOptions::default()
    };
    let client = McpClient::connect(&fx.config("srv", &["--on-probe", "silent"]), options)
        .await
        .unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    client.close().await;
}

#[tokio::test]
async fn stdio_legacy_server_that_exits_on_the_probe_is_restarted() {
    let fx = StdioFixture::new();
    let client = McpClient::connect(
        &fx.config("srv", &["--on-probe", "exit"]),
        ClientOptions::default(),
    )
    .await
    .expect("restart with initialize");
    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    client.close().await;
    assert_eq!(count(&fx, "request before initialize"), 1);
}

#[tokio::test]
async fn stdio_modern_server_slower_than_the_probe_is_not_mistaken_for_legacy() {
    let fx = StdioFixture::new();
    let options = ClientOptions {
        probe_timeout: Duration::from_millis(50),
        ..ClientOptions::default()
    };
    let config = fx.config("srv", &["--era", "modern", "--startup-delay-ms", "600"]);
    let client = McpClient::connect(&config, options).await.unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some(MODERN));
    client.close().await;
}

#[tokio::test]
async fn stdio_dual_era_server_prefers_modern_and_falls_back_to_a_listed_version() {
    let fx = StdioFixture::new();
    let client = McpClient::connect(
        &fx.config("srv", &["--era", "dual"]),
        ClientOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some(MODERN));
    client.close().await;
    assert!(!fx.log_contains("initialize"));

    // Its modern revision is unknown to Shale, but it lists a legacy one.
    let fx = StdioFixture::new();
    let args = ["--era", "dual", "--versions", "2099-01-01,2025-06-18"];
    let client = McpClient::connect(&fx.config("srv", &args), ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    client.close().await;
    assert!(fx.log_contains("requested version 2025-06-18"));
}

#[tokio::test]
async fn stdio_server_without_a_common_version_gets_an_actionable_error() {
    let fx = StdioFixture::new();
    let args = ["--era", "modern", "--versions", "2099-01-01"];
    let err = McpClient::connect(&fx.config("srv", &args), ClientOptions::default())
        .await
        .expect_err("no common version");
    assert!(matches!(&err, McpError::UnsupportedVersion(v) if v == "2099-01-01"));
    assert!(
        err.to_string()
            .contains("server only supports protocol 2099-01-01"),
        "{err}"
    );
    // A recognized modern error must not trigger the legacy fallback.
    assert!(!fx.log_contains("rejected legacy"));
}

#[tokio::test]
async fn stdio_missing_result_type_counts_as_complete() {
    let fx = StdioFixture::new();
    let manager =
        connected_manager(fx.config("srv", &["--era", "modern", "--omit-result-type"])).await;
    let out = call(&manager, "read_file", json!({"path": "hello.txt"}), LONG).await;
    assert!(!out.is_error);
    assert_eq!(out.content, "hello from the sandbox");
    manager.shutdown().await;
}

#[tokio::test]
async fn stdio_input_required_results_are_never_shown_as_tool_output() {
    let fx = StdioFixture::new();
    let manager = connected_manager(fx.config("srv", &["--era", "modern"])).await;
    let out = call(&manager, "needs_state", json!({}), LONG).await;
    assert_eq!(
        (out.is_error, out.content.as_str()),
        (false, "state echoed")
    );

    let out = call(&manager, "needs_input", json!({}), LONG).await;
    // The mock sends a question without a message.
    assert!(
        out.is_error
            && out
                .content
                .contains("refused the server's request for input")
    );
    assert_eq!(count(&fx, "tools/call needs_input"), 1);

    let out = call(&manager, "loops_forever", json!({}), LONG).await;
    assert!(out.is_error && out.content.contains("without completing"));
    assert_eq!(count(&fx, "tools/call loops_forever"), 4);
    // The server behaved correctly, so this must not count as a failure.
    assert_eq!(manager.consecutive_failures("srv"), 0);
    manager.shutdown().await;
}

#[tokio::test]
async fn a_client_that_cannot_ask_offers_no_elicitation() {
    let fx = StdioFixture::new();
    let config = fx.config("srv", &["--era", "modern"]);
    let client = McpClient::connect(&config, ClientOptions::default())
        .await
        .unwrap();
    assert!(fx.log_contains("capabilities {}"));
    client.close().await;
}

#[tokio::test]
async fn manager_probes_a_legacy_server_only_once() {
    let fx = StdioFixture::new();
    let manager = connected_manager(fx.config("srv", &[])).await;
    manager.disconnect("srv").await;
    manager.connect("srv").await.unwrap();
    assert_eq!(count(&fx, "requested version"), 2);
    assert_eq!(count(&fx, "request before initialize"), 1);
    manager.shutdown().await;
}

#[tokio::test]
async fn stdio_server_that_refuses_the_newest_version_gets_one_older_attempt() {
    // (how the server refuses, version asked for next)
    for (how, next) in [("list", "2024-11-05"), ("text", "2025-03-26")] {
        let fx = StdioFixture::new();
        let manager = connected_manager(fx.config("srv", &["--refuse-newer-versions", how])).await;
        // The second connection skips the probe and must recover as well.
        manager.disconnect("srv").await;
        manager.connect("srv").await.unwrap();
        assert_eq!(count(&fx, "request before initialize"), 1, "{how}");
        assert_eq!(count(&fx, "refused version 2025-11-25"), 2, "{how}");
        assert_eq!(count(&fx, "requested version"), 2, "{how}");
        assert_eq!(count(&fx, &format!("requested version {next}")), 2, "{how}");
        manager.shutdown().await;
    }

    // An error that is not about the version is reported at once.
    let fx = StdioFixture::new();
    let config = fx.config("srv", &["--refuse-newer-versions", "other"]);
    let err = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("database is locked"), "{err}");
    assert_eq!(count(&fx, "refused version"), 1);
    assert_eq!(count(&fx, "requested version"), 0);
}

// ---- Streamable HTTP ------------------------------------------------------

fn http(url: &str) -> McpServerConfig {
    http_config("srv", url, BTreeMap::new())
}

#[tokio::test]
async fn http_modern_requests_are_stateless_and_mirror_the_body() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    let manager = connected_manager(http(&server.url())).await;
    let names: Vec<String> = manager.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(
        names,
        ["query", "slow"],
        "a tool with an invalid `x-mcp-header` must be excluded"
    );
    // The mock rejects the call unless every required header matches.
    let out = call(&manager, "query", json!({"region": "us-west1"}), LONG).await;
    assert_eq!(out.content, r#"region="us-west1""#);

    // Closing the response is the cancellation signal; nothing is posted.
    let out = call(&manager, "slow", json!({}), Duration::from_millis(200)).await;
    assert!(out.is_error);
    manager.shutdown().await;
    let log = server.state.log_lines();
    for unexpected in ["rejected", "notification", "DELETE", "legacy"] {
        assert_eq!(server.state.count(unexpected), 0, "{unexpected}: {log:?}");
    }
}

#[tokio::test]
async fn http_legacy_server_falls_back_to_initialize() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let client = McpClient::connect(&http(&server.url()), ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    assert!(server.state.log_contains("server/discover rejected"));
    assert!(server.state.log_contains("requested version 2025-11-25"));
    client.close().await;
}

#[tokio::test]
async fn http_server_that_speaks_only_2025_11_25_connects() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    *server.state.protocol_version.lock().unwrap() = "2025-11-25";
    let client = McpClient::connect(&http(&server.url()), ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some("2025-11-25"));
    assert!(client.has_tool("read_file"));
    assert!(
        server
            .state
            .log_contains("request tools/list proto=2025-11-25")
    );
    client.close().await;
}

#[tokio::test]
async fn http_version_refusals_lead_to_one_older_attempt() {
    let error = |id: Value, error: Value| json!({"jsonrpc": "2.0", "id": id, "error": error});
    // The example from the specification.
    let listed = json!({
        "code": -32602,
        "message": "Unsupported protocol version",
        "data": {"supported": ["2024-11-05", "2025-06-18"], "requested": "2025-11-25"}
    });
    // What GitLab's server answers: no list, and an `id` of `null`.
    let gitlab = json!({
        "code": -32602,
        "message": "Invalid params",
        "data": {"params": "Unsupported protocol version '2025-11-25'. Supported: 2025-03-26"}
    });
    let modern_code = json!({
        "code": -32022,
        "message": "Unsupported protocol version",
        "data": {"supported": ["2025-06-18"], "requested": "2025-11-25"}
    });
    let bad = StatusCode::BAD_REQUEST;
    for (status, body, accepted) in [
        (bad, error(json!(1), listed), "2025-06-18"),
        (bad, error(Value::Null, gitlab.clone()), "2025-03-26"),
        (StatusCode::OK, error(Value::Null, gitlab), "2025-03-26"),
        (bad, error(json!(1), modern_code), "2025-06-18"),
        (bad, json!("Unsupported protocol version"), "2025-03-26"),
    ] {
        let fx = StdioFixture::new();
        let server = TestHttpServer::start(fx.root.clone(), None).await;
        *server.state.protocol_version.lock().unwrap() = accepted;
        *server.state.initialize_refusal.lock().unwrap() = Some((status, body.clone()));
        let client = McpClient::connect(&http(&server.url()), ClientOptions::default())
            .await
            .unwrap_or_else(|err| panic!("{status} {body}: {err}"));
        assert_eq!(client.protocol_version().as_deref(), Some(accepted));
        assert!(client.has_tool("read_file"));
        assert_eq!(server.state.init_count.load(Ordering::SeqCst), 2, "{body}");
        client.close().await;
    }
}

#[tokio::test]
async fn http_refusals_that_are_final_or_not_about_the_version_are_not_repeated() {
    for (error, attempts, text) in [
        // It refuses the older version too, so there is no third attempt.
        (
            json!({"code": -32602, "message": "Unsupported protocol version"}),
            2,
            "Unsupported protocol version",
        ),
        (
            json!({"code": -32602, "message": "Invalid params"}),
            1,
            "Invalid params",
        ),
    ] {
        let fx = StdioFixture::new();
        let server = TestHttpServer::start(fx.root.clone(), None).await;
        *server.state.protocol_version.lock().unwrap() = "2099-01-01";
        let body = json!({"jsonrpc": "2.0", "id": 1, "error": error});
        *server.state.initialize_refusal.lock().unwrap() = Some((StatusCode::BAD_REQUEST, body));
        let err = McpClient::connect(&http(&server.url()), ClientOptions::default())
            .await
            .expect_err("refused");
        assert!(err.to_string().contains(text), "{err}");
        assert_eq!(server.state.init_count.load(Ordering::SeqCst), attempts);
    }
}

#[tokio::test]
async fn http_modern_server_is_recognized_when_only_initialize_names_its_version() {
    // The probe is throttled, so only the refusal of `initialize` shows that
    // the server is modern.
    let server = ModernHttpServer::start(&[MODERN]).await;
    server
        .state
        .throttle_next_probe
        .store(true, Ordering::SeqCst);
    let client = McpClient::connect(&http(&server.url()), ClientOptions::default())
        .await
        .expect("connect");
    assert_eq!(client.protocol_version().as_deref(), Some(MODERN));
    assert_eq!(server.state.count("throttled server/discover"), 1);
    assert_eq!(server.state.count("rejected initialize"), 1);
    client.close().await;
}

#[tokio::test]
async fn http_modern_error_body_is_not_treated_as_legacy() {
    let server = ModernHttpServer::start(&["2099-01-01"]).await;
    let err = McpClient::connect(&http(&server.url()), ClientOptions::default())
        .await
        .expect_err("no common version");
    assert!(
        err.to_string()
            .contains("server only supports protocol 2099-01-01"),
        "{err}"
    );
    assert_eq!(server.state.count("rejected initialize"), 0);
}

#[tokio::test]
async fn http_server_upgraded_while_connected_is_renegotiated_once() {
    // Starts as a server that knows no modern revision Shale speaks.
    let server = ModernHttpServer::start(&["2025-06-18"]).await;
    server.state.legacy.store(true, Ordering::SeqCst);
    let manager = connected_manager(http(&server.url())).await;
    assert_eq!(server.state.count("legacy initialize"), 1);

    server.state.legacy.store(false, Ordering::SeqCst);
    *server.state.supported.lock().unwrap() = vec![MODERN.to_owned()];
    let out = call(&manager, "query", json!({}), LONG).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(server.state.count("executed query"), 1);
    assert_eq!(server.state.count("modern tools/call"), 1);
    manager.shutdown().await;
}

#[tokio::test]
async fn http_server_that_changes_its_era_without_saying_so_is_recognized() {
    // Legacy to modern: such servers answer `-32020` or `-32602`, without the
    // versions they support.
    for code in [-32020, -32602] {
        let server = ModernHttpServer::start(&["2025-06-18"]).await;
        server.state.legacy.store(true, Ordering::SeqCst);
        let manager = connected_manager(http(&server.url())).await;
        server.state.legacy.store(false, Ordering::SeqCst);
        server
            .state
            .legacy_refusal_code
            .store(code, Ordering::SeqCst);
        *server.state.supported.lock().unwrap() = vec![MODERN.to_owned()];
        expect_one_failed_call(&manager, &server, code).await;
        assert_eq!(server.state.count("modern tools/call"), 1, "{code}");
        manager.shutdown().await;
    }

    // Modern to legacy: the server wants a session.
    let server = ModernHttpServer::start(&[MODERN]).await;
    let manager = connected_manager(http(&server.url())).await;
    server.state.legacy.store(true, Ordering::SeqCst);
    server.state.sessions_only.store(true, Ordering::SeqCst);
    expect_one_failed_call(&manager, &server, -32000).await;
    assert_eq!(server.state.count("legacy tools/call"), 1);
    manager.shutdown().await;
}

/// The call that meets the changed server is not repeated, but the next works.
async fn expect_one_failed_call(manager: &McpManager, server: &ModernHttpServer, code: i64) {
    let out = call(manager, "query", json!({}), LONG).await;
    assert!(
        out.is_error && out.content.contains("changed its protocol version"),
        "{code}: {}",
        out.content
    );
    assert_eq!(server.state.count("executed query"), 0, "{code}");
    assert_eq!(manager.consecutive_failures("srv"), 0, "{code}");
    let out = call(manager, "query", json!({}), LONG).await;
    assert!(!out.is_error, "{code}: {}", out.content);
    assert_eq!(server.state.count("executed query"), 1, "{code}");
}

#[tokio::test]
async fn http_modern_tool_list_is_requested_again_when_its_stream_breaks() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    server.state.break_next_list.store(true, Ordering::SeqCst);
    let client = McpClient::connect(&http(&server.url()), ClientOptions::default())
        .await
        .expect("connect");
    assert!(client.has_tool("query"));
    assert_eq!(server.state.count("modern tools/list"), 2);
    assert_eq!(server.state.count("GET"), 0, "modern streams cannot resume");
    client.close().await;
}

#[tokio::test]
async fn http_header_mismatch_refreshes_tools_without_resending_the_call() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    let manager = connected_manager(http(&server.url())).await;
    server.state.renamed_header.store(true, Ordering::SeqCst);

    let out = call(&manager, "query", json!({"region": "eu"}), LONG).await;
    assert!(out.is_error && out.content.contains("Header mismatch"));
    assert_eq!(server.state.count("rejected tools/call"), 1);
    assert_eq!(manager.consecutive_failures("srv"), 0);

    // The refreshed definition names the new header, so a new call succeeds.
    let out = call(&manager, "query", json!({"region": "eu"}), LONG).await;
    assert_eq!(out.content, r#"region="eu""#);
    manager.shutdown().await;
}

// ---- subscriptions/listen -------------------------------------------------

async fn sees_extra_tool(manager: &McpManager) -> bool {
    eventually(LONG, || {
        manager.tools().iter().any(|t| t.name == "extra_tool")
    })
    .await
}

#[tokio::test]
async fn stdio_modern_and_dual_era_servers_report_tool_changes() {
    for era in ["modern", "dual"] {
        let fx = StdioFixture::new();
        let manager = connected_manager(fx.config("srv", &["--era", era])).await;
        assert!(
            eventually(LONG, || fx.log_contains("modern subscriptions/listen")).await,
            "{era}: no subscription"
        );
        assert!(!manager.tools().iter().any(|t| t.name == "extra_tool"));
        call(&manager, "add_tool", json!({}), LONG).await;
        assert!(
            sees_extra_tool(&manager).await,
            "{era}: {:?}",
            fx.log_lines()
        );
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn stdio_subscription_ended_by_the_server_is_reopened() {
    for how in ["response", "cancelled"] {
        let fx = StdioFixture::new();
        let manager = connected_manager(fx.config("srv", &["--era", "modern"])).await;
        assert!(eventually(LONG, || fx.log_contains("modern subscriptions/listen")).await);
        call(&manager, "end_subscription", json!({"how": how}), LONG).await;
        assert!(
            sees_extra_tool(&manager).await,
            "{how}: {:?}",
            fx.log_lines()
        );
        assert_eq!(count(&fx, "modern subscriptions/listen"), 2, "{how}");
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn http_modern_server_reports_tool_changes_and_stream_closes_on_disconnect() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    let manager = connected_manager(http(&server.url())).await;
    let open_streams = || server.state.open_streams.load(Ordering::SeqCst);
    assert!(eventually(LONG, || open_streams() == 1).await);

    server.state.extra_tool.store(true, Ordering::SeqCst);
    server.state.announce_tool_change();
    assert!(sees_extra_tool(&manager).await);
    // The long-lived stream must not hold up ordinary calls.
    let out = call(&manager, "query", json!({}), LONG).await;
    assert!(!out.is_error);

    manager.disconnect("srv").await;
    assert!(
        eventually(LONG, || open_streams() == 0).await,
        "the subscription stream was left open"
    );
    assert_eq!(server.state.count("modern subscriptions/listen"), 1);
    assert_eq!(server.state.count("notification"), 0);
}

#[tokio::test]
async fn http_dropped_subscription_is_reopened_and_missed_changes_are_read() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    let manager = connected_manager(http(&server.url())).await;
    let open_streams = || server.state.open_streams.load(Ordering::SeqCst);
    assert!(eventually(LONG, || open_streams() == 1).await);

    // The change happens while disconnected, so it is never announced.
    server.state.extra_tool.store(true, Ordering::SeqCst);
    server.state.drop_streams();
    assert!(sees_extra_tool(&manager).await);
    assert_eq!(server.state.count("modern subscriptions/listen"), 2);
    manager.shutdown().await;
}

#[tokio::test]
async fn http_subscription_survives_a_proxy_that_answers_404_for_a_while() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    let manager = connected_manager(http(&server.url())).await;
    let open_streams = || server.state.open_streams.load(Ordering::SeqCst);
    assert!(eventually(LONG, || open_streams() == 1).await);

    server.state.extra_tool.store(true, Ordering::SeqCst);
    server.state.outage.store(true, Ordering::SeqCst);
    server.state.drop_streams();
    // The client also checks whether the server itself is gone.
    let refused = |method: &str| server.state.count(&format!("outage {method}")) > 0;
    assert!(
        eventually(LONG, || refused("subscriptions/listen")
            && refused("tools/list"))
        .await
    );
    server.state.outage.store(false, Ordering::SeqCst);

    assert!(sees_extra_tool(&manager).await);
    assert!(eventually(LONG, || open_streams() == 1).await);
    manager.shutdown().await;
}

/// The server itself still works, so every check of it succeeds. That must not
/// open the forbidden subscription again and again.
#[tokio::test]
async fn http_subscription_forbidden_by_a_gateway_is_not_repeated() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    server
        .state
        .forbid_subscriptions
        .store(true, Ordering::SeqCst);
    let manager = connected_manager(http(&server.url())).await;
    assert!(
        eventually(LONG, || {
            server.state.count("modern subscriptions/listen") == 1
                && server.state.count("modern tools/list") >= 2
        })
        .await,
        "the refusal must be followed by one check of the server"
    );
    let lists = server.state.count("modern tools/list");
    // Many times the pause before a repeated check.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let out = call(&manager, "query", json!({}), LONG).await;
    assert!(!out.is_error);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.state.count("modern subscriptions/listen"), 1);
    assert_eq!(server.state.count("modern tools/list"), lists);
    manager.shutdown().await;
}

#[tokio::test]
async fn http_server_without_subscriptions_is_asked_only_once() {
    let server = ModernHttpServer::start(&[MODERN]).await;
    server
        .state
        .refuse_subscriptions
        .store(true, Ordering::SeqCst);
    let manager = connected_manager(http(&server.url())).await;
    assert!(
        eventually(LONG, || {
            server.state.count("modern subscriptions/listen") == 1
        })
        .await
    );
    // Longer than the first reconnect delay.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(server.state.count("modern subscriptions/listen"), 1);
    let out = call(&manager, "query", json!({}), LONG).await;
    assert!(!out.is_error);
    manager.shutdown().await;
}
