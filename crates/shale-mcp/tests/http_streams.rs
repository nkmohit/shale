//! Resuming dropped response streams (#475) and the standalone server stream
//! that carries `notifications/tools/list_changed` (#476).

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::json;
use shale_core::{ToolCallOutput, ToolCallRecord};
use shale_mcp::McpManager;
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
