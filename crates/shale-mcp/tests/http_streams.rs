//! Resuming dropped response streams (#475) and the standalone server stream
//! that carries `notifications/tools/list_changed` (#476), including how both
//! and the session itself survive a server outage.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;
use shale_core::{ToolCallOutput, ToolCallRecord};
use shale_mcp::http::HttpTransport;
use shale_mcp::transport::{Transport, transport_event_channel};
use shale_mcp::{MAX_CONSECUTIVE_FAILURES, McpError, McpManager};
use support::http_server::TestHttpServer;
use support::{StdioFixture, eventually, http_config};

const WAIT: Duration = Duration::from_secs(10);

async fn connect(server: &TestHttpServer) -> Arc<McpManager> {
    let manager = Arc::new(McpManager::new());
    manager
        .upsert_server(http_config("srv", &server.url(), BTreeMap::new()))
        .await;
    manager.connect("srv").await.unwrap();
    manager
}

async fn call(manager: &McpManager, tool: &str) -> ToolCallOutput {
    let id = manager
        .request_approval(ToolCallRecord::pending("srv", tool, json!({})))
        .unwrap();
    manager.approve(id).unwrap();
    manager
        .await_and_execute(id, WAIT)
        .await
        .unwrap()
        .output
        .unwrap()
}

fn count_lines(server: &TestHttpServer, prefix: &str) -> usize {
    server
        .state
        .log_lines()
        .iter()
        .filter(|line| line.starts_with(prefix))
        .count()
}

fn has_tool(manager: &McpManager, name: &str) -> bool {
    manager.tools().iter().any(|tool| tool.name == name)
}

/// JSON-RPC id of the only `tools/call` the server executed.
fn executed_call_id(server: &TestHttpServer) -> String {
    let lines = server.state.log_lines();
    let mut ids = lines
        .iter()
        .filter(|line| line.starts_with("tools/call "))
        .filter_map(|line| line.split_once(" id="));
    let (_, id) = ids.next().expect("a tools/call was logged");
    assert!(ids.next().is_none(), "called more than once: {lines:?}");
    id.to_owned()
}

#[tokio::test]
async fn dropped_response_stream_is_resumed_without_repeating_the_call() {
    for tool in ["drop_stream", "drop_connection"] {
        let fx = StdioFixture::new();
        let server = TestHttpServer::start(fx.root.clone(), None).await;
        let manager = connect(&server).await;

        let started = Instant::now();
        let output = call(&manager, tool).await;
        assert!(!output.is_error, "{tool}: {output:?}");
        assert_eq!(output.content, "finished after the drop");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "{tool}: both reconnects must wait for `retry`"
        );

        assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1);
        let id = executed_call_id(&server);
        // The second resume continues from the id sent by the first one.
        for event in ["start", "poll"] {
            let expected = format!(
                "GET session=sess-1 proto=2025-03-26 accept=text/event-stream \
                 last-event-id={event}-{id}"
            );
            assert_eq!(count_lines(&server, &expected), 1, "{tool}: {expected}");
        }
        assert!(!server.state.log_contains("notifications/cancelled"));
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn unresumable_call_is_cancelled_on_the_server_and_never_repeated() {
    for tool in [
        "drop_without_event_id",
        "drop_without_get",
        "drop_and_expire_session",
    ] {
        let fx = StdioFixture::new();
        let server = TestHttpServer::start(fx.root.clone(), None).await;
        let manager = connect(&server).await;

        let output = call(&manager, tool).await;
        assert!(output.is_error, "{tool}: {output:?}");
        assert!(
            output.content.contains("may still have taken effect"),
            "{tool}: {output:?}"
        );
        assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1, "{tool}");
        assert_eq!(server.state.init_count.load(Ordering::SeqCst), 1, "{tool}");

        // The cancellation is sent before the failure is reported.
        if tool == "drop_and_expire_session" {
            assert!(
                server
                    .state
                    .log_contains("notifications/cancelled rejected: unknown session")
            );
        } else {
            let id = executed_call_id(&server);
            let cancelled = server
                .state
                .log_lines()
                .into_iter()
                .find(|line| line.starts_with("notification notifications/cancelled"))
                .unwrap_or_else(|| panic!("{tool}: no cancellation"));
            assert!(
                cancelled.contains(&format!("\"requestId\":{id}")),
                "{cancelled}"
            );
        }
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn list_changed_on_the_server_stream_refreshes_tools() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    server
        .state
        .offer_server_stream
        .store(true, Ordering::SeqCst);
    let manager = connect(&server).await;
    let opened = "GET session=sess-1 proto=2025-03-26 accept=text/event-stream last-event-id=";
    assert!(eventually(WAIT, || count_lines(&server, opened) == 1).await);
    assert!(!has_tool(&manager, "added_later"));

    server.add_tool("added_later");
    server.send_on_server_stream(
        "id: ev-1\nretry: 20\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
    );
    assert!(eventually(WAIT, || has_tool(&manager, "added_later")).await);

    // Requests from the server are answered on this stream too.
    server.send_on_server_stream(
        "id: ev-2\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"stream-ping\",\"method\":\"ping\"}\n\n",
    );
    assert!(
        eventually(WAIT, || server
            .state
            .log_contains("client-response stream-ping"))
        .await
    );

    // A closed stream is reopened from the last event.
    server.end_server_stream();
    assert!(eventually(WAIT, || server.state.log_contains("last-event-id=ev-2")).await);

    manager.disconnect("srv").await;
    assert!(server.state.log_contains("DELETE session=sess-1"));
    assert!(eventually(WAIT, || count_lines(&server, "server stream closed") == 2).await);
}

#[tokio::test]
async fn reopening_without_an_event_id_lists_tools_again() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    server
        .state
        .offer_server_stream
        .store(true, Ordering::SeqCst);
    let manager = connect(&server).await;
    assert!(eventually(WAIT, || count_lines(&server, "GET ") == 1).await);

    // The change happens while no stream is open, and nothing can replay it.
    server.add_tool("added_while_away");
    server.end_server_stream();
    assert!(eventually(WAIT, || has_tool(&manager, "added_while_away")).await);
    manager.shutdown().await;
}

#[tokio::test]
async fn expired_session_is_reestablished_from_the_server_stream() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    server
        .state
        .offer_server_stream
        .store(true, Ordering::SeqCst);
    let manager = connect(&server).await;
    assert!(eventually(WAIT, || count_lines(&server, "GET ") == 1).await);

    server.add_tool("added_with_new_session");
    server.expire_sessions();
    server.end_server_stream();
    assert!(eventually(WAIT, || has_tool(&manager, "added_with_new_session")).await);
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 2);
    assert!(eventually(WAIT, || count_lines(&server, "GET session=sess-2") == 1).await);
    manager.shutdown().await;
}

#[tokio::test]
async fn server_without_a_stream_is_asked_once_and_keeps_working() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    server
        .state
        .advertise_list_changed
        .store(true, Ordering::SeqCst);
    let manager = connect(&server).await;
    assert!(eventually(WAIT, || count_lines(&server, "GET ") == 1).await);

    // Longer than the first reconnect delay.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(count_lines(&server, "GET "), 1);
    assert!(!call(&manager, "read_file").await.content.is_empty());
    manager.shutdown().await;
}

/// Takes an idle server down behind a proxy that answers `404`, and waits
/// until the client has failed to start a new session in the meantime.
async fn idle_outage(server: &TestHttpServer) {
    assert!(eventually(WAIT, || count_lines(server, "GET ") == 1).await);
    server.begin_outage(StatusCode::NOT_FOUND);
    assert!(eventually(WAIT, || count_lines(server, "outage POST initialize") > 0).await);
    server.expire_sessions();
}

#[tokio::test]
async fn next_call_succeeds_after_an_outage_while_idle() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    server
        .state
        .offer_server_stream
        .store(true, Ordering::SeqCst);
    let manager = connect(&server).await;
    idle_outage(&server).await;
    server.end_outage();

    let output = call(&manager, "drop_stream").await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1);
    manager.shutdown().await;
}

#[tokio::test]
async fn idle_connection_recovers_from_an_outage_by_itself() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    server
        .state
        .offer_server_stream
        .store(true, Ordering::SeqCst);
    let manager = connect(&server).await;
    idle_outage(&server).await;
    server.add_tool("added_by_redeploy");
    server.end_outage();

    assert!(eventually(WAIT, || has_tool(&manager, "added_by_redeploy")).await);
    // The new session has a server stream of its own.
    assert!(eventually(WAIT, || count_lines(&server, "GET session=sess-2") == 1).await);
    manager.shutdown().await;
}

#[tokio::test]
async fn failed_calls_during_an_outage_never_disconnect_the_server() {
    for status in [StatusCode::NOT_FOUND, StatusCode::BAD_GATEWAY] {
        let fx = StdioFixture::new();
        let server = TestHttpServer::start(fx.root.clone(), None).await;
        let manager = connect(&server).await;
        server.begin_outage(status);
        for _ in 0..=MAX_CONSECUTIVE_FAILURES {
            assert!(call(&manager, "drop_stream").await.is_error);
        }
        server.expire_sessions();
        server.end_outage();

        let output = call(&manager, "drop_stream").await;
        assert!(!output.is_error, "{status}: {output:?}");
        assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1);
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn half_finished_handshake_is_repeated_by_the_next_call() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = connect(&server).await;
    server.expire_sessions();
    server
        .state
        .refuse_next_initialized
        .store(true, Ordering::SeqCst);

    let output = call(&manager, "drop_stream").await;
    assert!(output.is_error);
    assert!(output.content.contains("was not carried out"), "{output:?}");
    assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 0);

    let output = call(&manager, "drop_stream").await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 3);
    manager.shutdown().await;
}

#[tokio::test]
async fn session_replaced_by_a_tool_call_refreshes_tools() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = connect(&server).await;
    server.add_tool("added_by_redeploy");
    server.expire_sessions();

    // No server stream exists, so only the call can notice the new session.
    assert!(!call(&manager, "drop_stream").await.is_error);
    assert!(eventually(WAIT, || has_tool(&manager, "added_by_redeploy")).await);
    assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 2);
    manager.shutdown().await;
}

#[tokio::test]
async fn running_call_survives_an_outage_and_runs_once() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = connect(&server).await;

    let outage = async {
        assert!(eventually(WAIT, || count_lines(&server, "outage GET") >= 5).await);
        server.end_outage();
    };
    let (output, ()) = tokio::join!(call(&manager, "drop_into_outage"), outage);
    assert!(!output.is_error, "{output:?}");
    assert_eq!(output.content, "finished after the drop");
    assert_eq!(server.state.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.state.init_count.load(Ordering::SeqCst), 1);
    assert!(!server.state.log_contains("notifications/cancelled"));
    manager.shutdown().await;
}

#[tokio::test]
async fn turning_the_server_off_stops_resuming() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = connect(&server).await;

    let turn_off = async {
        assert!(eventually(WAIT, || count_lines(&server, "outage GET") >= 4).await);
        manager.disconnect("srv").await;
    };
    let (output, ()) = tokio::join!(call(&manager, "drop_into_outage"), turn_off);
    assert!(output.content.contains("was disconnected"), "{output:?}");

    // Longer than the pause that was running.
    let resumes = count_lines(&server, "outage GET");
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(count_lines(&server, "outage GET"), resumes);
}

#[tokio::test]
async fn only_legacy_sessions_use_get_streams() {
    let fx = StdioFixture::new();
    let server = TestHttpServer::start(fx.root.clone(), None).await;
    let (events, _receiver) = transport_event_channel(8);
    let transport = Arc::new(HttpTransport::new(&server.url(), &BTreeMap::new(), events).unwrap());
    transport
        .request(1, "initialize", Some(json!({})))
        .await
        .unwrap();
    transport.set_protocol_version("2026-07-28");
    transport
        .notify("notifications/initialized", None)
        .await
        .unwrap();
    Arc::clone(&transport).open_server_stream();

    let lost = transport
        .request(2, "tools/call", Some(json!({"name": "drop_stream"})))
        .await;
    assert!(matches!(lost, Err(McpError::ResponseLost(_))), "{lost:?}");
    assert_eq!(count_lines(&server, "GET "), 0);
    transport.shutdown().await;
}
