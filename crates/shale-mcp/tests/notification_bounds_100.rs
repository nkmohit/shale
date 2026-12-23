//! Regression tests for Issue #100: bounded MCP transport notification queue,
//! notification `params` size cap, coalesced/single-flight `tools/list_changed`
//! refreshes, and prioritized `Closed` delivery during active refreshes.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use shale_mcp::{
    ClientOptions, MAX_NOTIFICATION_METHOD_BYTES, MAX_NOTIFICATION_PARAMS_BYTES, McpClient,
    McpResult, PROTOCOL_VERSION, TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEvent,
    transport_event_channel,
};
use support::eventually;
use tokio::sync::Notify;

#[tokio::test]
async fn bounded_channel_drops_overflow_caps_params_and_prioritizes_closed() {
    let cap = 8;
    let (tx, mut rx) = transport_event_channel(cap);

    // Flood 1,000 oversized notifications without draining the receiver.
    let huge = "x".repeat(MAX_NOTIFICATION_PARAMS_BYTES * 4);
    for i in 0..1_000u64 {
        tx.send_notification(
            "notifications/message".to_owned(),
            Some(json!({"seq": i, "payload": huge})),
        );
    }

    assert_eq!(tx.dropped_notifications(), (1_000 - cap) as u64);
    assert_eq!(tx.truncated_notification_params(), 1_000);
    assert_eq!(rx.dropped_notifications(), (1_000 - cap) as u64);
    assert_eq!(rx.truncated_notification_params(), 1_000);

    // Oversized method names are dropped immediately.
    tx.send_notification("n".repeat(MAX_NOTIFICATION_METHOD_BYTES + 1), None);
    assert_eq!(tx.dropped_notifications(), (1_000 - cap + 1) as u64);

    // `Closed` must never be dropped and must arrive ahead of the queued backlog.
    tx.send_closed("eof".to_owned());
    let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("recv timed out");
    assert_eq!(first, Some(TransportEvent::Closed("eof".to_owned())));
    assert_eq!(rx.recv().await, None);

    // Verify small params are preserved while oversized params are stripped to `None`.
    let (tx2, mut rx2) = transport_event_channel(4);
    tx2.send_notification(
        "notifications/message".to_owned(),
        Some(json!({"ok": true})),
    );
    tx2.send_notification(
        "notifications/message".to_owned(),
        Some(json!({"blob": "y".repeat(MAX_NOTIFICATION_PARAMS_BYTES + 128)})),
    );
    drop(tx2);

    assert_eq!(
        rx2.recv().await,
        Some(TransportEvent::Notification {
            method: "notifications/message".to_owned(),
            params: Some(json!({"ok": true})),
        })
    );
    assert_eq!(
        rx2.recv().await,
        Some(TransportEvent::Notification {
            method: "notifications/message".to_owned(),
            params: None,
        })
    );
    assert_eq!(rx2.recv().await, None);
    assert_eq!(rx2.truncated_notification_params(), 1);
}

struct StormTransport {
    list_calls: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    tools: Mutex<Vec<Value>>,
    /// When set, the 2nd `tools/list` call signals `refresh_started` and waits
    /// on `release_refresh` before returning.
    block_second_list: bool,
    refresh_started: Notify,
    release_refresh: Notify,
}

impl StormTransport {
    fn new(block_second_list: bool) -> Arc<Self> {
        Arc::new(Self {
            list_calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            tools: Mutex::new(vec![json!({
                "name": "tool_v1",
                "description": "initial",
                "inputSchema": {"type": "object", "properties": {}}
            })]),
            block_second_list,
            refresh_started: Notify::new(),
            release_refresh: Notify::new(),
        })
    }

    fn set_tool(&self, name: &str) {
        let mut guard = self.tools.lock().unwrap_or_else(|p| p.into_inner());
        *guard = vec![json!({
            "name": name,
            "description": name,
            "inputSchema": {"type": "object", "properties": {}}
        })];
    }
}

#[async_trait]
impl Transport for StormTransport {
    async fn request(&self, _id: u64, method: &str, _params: Option<Value>) -> McpResult<Value> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "storm-mock"}
            })),
            "tools/list" => {
                let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(active, Ordering::SeqCst);
                let call_num = self.list_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if self.block_second_list && call_num == 2 {
                    self.refresh_started.notify_one();
                    self.release_refresh.notified().await;
                }
                let snapshot = self.tools.lock().unwrap_or_else(|p| p.into_inner()).clone();
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({ "tools": snapshot }))
            }
            _ => Ok(json!({})),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    async fn shutdown(&self) {}
}

#[tokio::test]
async fn tools_list_changed_storm_is_coalesced_and_single_flight() {
    let transport = StormTransport::new(true);
    let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let options = ClientOptions {
        list_changed_debounce: Duration::from_millis(50),
        ..ClientOptions::default()
    };
    let client = McpClient::from_transport("storm".into(), transport.clone(), rx, options)
        .await
        .expect("handshake should succeed");
    assert_eq!(transport.list_calls.load(Ordering::SeqCst), 1);
    assert!(client.has_tool("tool_v1"));

    // Wave 1: flood 5,000 `tools/list_changed` + 500 large `notifications/message`.
    transport.set_tool("tool_v2");
    let big_payload = "z".repeat(MAX_NOTIFICATION_PARAMS_BYTES * 2);
    for i in 0..500u64 {
        tx.send_notification(
            "notifications/message".to_owned(),
            Some(json!({"i": i, "data": big_payload})),
        );
    }
    for _ in 0..5_000 {
        tx.send_notification("notifications/tools/list_changed".to_owned(), None);
    }

    // Wait for the single coalesced refresh to start.
    tokio::time::timeout(Duration::from_secs(3), transport.refresh_started.notified())
        .await
        .expect("coalesced refresh never started");
    assert_eq!(transport.list_calls.load(Ordering::SeqCst), 2);
    assert_eq!(transport.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(tx.coalesced_tools_list_changed(), 5_000);
    assert!(tx.dropped_notifications() > 0);
    assert_eq!(tx.truncated_notification_params(), 500);

    // Wave 2: while refresh #2 is in flight, flood another 3,000 `list_changed`
    // and mutate the tool list to `tool_v3`.
    transport.set_tool("tool_v3");
    for _ in 0..3_000 {
        tx.send_notification("notifications/tools/list_changed".to_owned(), None);
    }
    // Release refresh #2; dirty flag must schedule exactly one follow-up refresh.
    transport.release_refresh.notify_one();

    assert!(
        eventually(Duration::from_secs(3), || client.has_tool("tool_v3")).await,
        "follow-up coalesced refresh did not pick up tool_v3"
    );

    // Wait past another debounce window and verify no extra refreshes fire.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        transport.list_calls.load(Ordering::SeqCst),
        3,
        "8,000 list_changed notifications should coalesce into at most 2 refreshes"
    );
    assert_eq!(
        transport.max_in_flight.load(Ordering::SeqCst),
        1,
        "refreshes must remain strictly single-flight"
    );
    drop(tx);
}

#[tokio::test]
async fn closed_event_preempts_in_flight_refresh_and_notification_backlog() {
    let transport = StormTransport::new(true);
    let (tx, rx) = transport_event_channel(16);
    let options = ClientOptions {
        list_timeout: Duration::from_secs(30),
        list_changed_debounce: Duration::from_millis(10),
        ..ClientOptions::default()
    };
    let client = McpClient::from_transport("preempt".into(), transport.clone(), rx, options)
        .await
        .expect("handshake should succeed");

    // Start a refresh that blocks indefinitely until `release_refresh`.
    tx.send_notification("notifications/tools/list_changed".to_owned(), None);
    tokio::time::timeout(Duration::from_secs(2), transport.refresh_started.notified())
        .await
        .expect("refresh did not start");

    // Saturate the notification queue and then send `Closed`.
    for i in 0..500u64 {
        tx.send_notification("notifications/message".to_owned(), Some(json!({"i": i})));
    }
    let started = Instant::now();
    tx.send_closed("peer reset".to_owned());

    assert!(
        eventually(Duration::from_secs(2), || {
            client.closed_reason().as_deref() == Some("peer reset")
        })
        .await,
        "Closed event did not preempt in-flight refresh"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "Closed took too long: {:?}",
        started.elapsed()
    );
    drop(tx);
}

#[tokio::test]
async fn unchanged_tool_list_refresh_does_not_bump_watchers() {
    let transport = StormTransport::new(false);
    let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let options = ClientOptions {
        list_changed_debounce: Duration::from_millis(20),
        ..ClientOptions::default()
    };
    let client = McpClient::from_transport("noop".into(), transport.clone(), rx, options)
        .await
        .expect("handshake should succeed");
    let mut watch_rx = client.subscribe();
    let _ = watch_rx.borrow_and_update();

    tx.send_notification("notifications/tools/list_changed".to_owned(), None);
    assert!(
        eventually(Duration::from_secs(2), || {
            transport.list_calls.load(Ordering::SeqCst) >= 2
        })
        .await,
        "refresh never ran"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !watch_rx.has_changed().unwrap_or(true),
        "identical tool list refresh must not trigger a UI snapshot bump"
    );
    drop(tx);
}
