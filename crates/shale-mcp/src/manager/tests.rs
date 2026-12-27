use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use shale_core::{McpServerConfig, McpServerStatus, McpTransport};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::client::CallHealth;
use crate::error::McpError;

use super::McpManager;
use super::connection::health_for_error;

const ATTEMPT_HEADER: &str = "x-test-attempt";

struct AttemptGate {
    entered: Arc<Notify>,
    entered_once: AtomicBool,
    release_tx: watch::Sender<bool>,
    release_rx: watch::Receiver<bool>,
    fail_status: Option<StatusCode>,
}

impl AttemptGate {
    fn new(fail_status: Option<StatusCode>) -> Arc<Self> {
        let (release_tx, release_rx) = watch::channel(false);
        Arc::new(Self {
            entered: Arc::new(Notify::new()),
            entered_once: AtomicBool::new(false),
            release_tx,
            release_rx,
            fail_status,
        })
    }

    fn release(&self) {
        let _ = self.release_tx.send(true);
    }

    async fn wait(&self) {
        if !self.entered_once.swap(true, Ordering::SeqCst) {
            self.entered.notify_one();
        }
        let mut rx = self.release_rx.clone();
        let _ = rx.wait_for(|&released| released).await;
    }
}

#[derive(Default)]
struct MockState {
    attempts: Mutex<HashMap<String, Arc<AttemptGate>>>,
    delete_gate: Mutex<Option<Arc<AttemptGate>>>,
}

struct MockServer {
    url: String,
    state: Arc<MockState>,
    task: JoinHandle<()>,
}

impl MockServer {
    async fn start() -> Self {
        let state = Arc::new(MockState::default());
        let app = Router::new()
            .route(
                "/mcp",
                post(handle_post)
                    .delete(handle_delete)
                    .get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            url: format!("http://{addr}/mcp"),
            state,
            task,
        }
    }

    fn gate_attempt(&self, tag: &str, fail_status: Option<StatusCode>) -> Arc<AttemptGate> {
        let gate = AttemptGate::new(fail_status);
        self.state
            .attempts
            .lock()
            .unwrap()
            .insert(tag.to_owned(), Arc::clone(&gate));
        gate
    }

    fn clear_attempt(&self, tag: &str) {
        if let Some(gate) = self.state.attempts.lock().unwrap().remove(tag) {
            gate.release();
        }
    }

    fn gate_delete(&self) -> Arc<AttemptGate> {
        let gate = AttemptGate::new(None);
        *self.state.delete_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    fn clear_delete_gate(&self) {
        if let Some(gate) = self.state.delete_gate.lock().unwrap().take() {
            gate.release();
        }
    }

    fn config(&self, id: &str, attempt_tag: Option<&str>) -> McpServerConfig {
        let mut headers = BTreeMap::new();
        if let Some(tag) = attempt_tag {
            headers.insert(ATTEMPT_HEADER.to_owned(), tag.to_owned());
        }
        McpServerConfig {
            id: id.to_owned(),
            name: id.to_owned(),
            transport: McpTransport::Http {
                url: self.url.clone(),
                headers,
            },
            enabled: true,
            tool_timeout_secs: None,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_post(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let gate = headers
        .get(ATTEMPT_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|tag| state.attempts.lock().unwrap().get(tag).cloned());
    if let Some(gate) = gate {
        gate.wait().await;
        if let Some(status) = gate.fail_status {
            return (status, "forced failure").into_response();
        }
    }

    let message: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let (session, payload) = match method {
        "initialize" => (
            Some("test-session"),
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mock", "version": "1.0" }
                }
            }),
        ),
        "tools/list" => (
            None,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": [] }
            }),
        ),
        _ => (
            None,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "method not found" }
            }),
        ),
    };
    let mut response = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response();
    if let Some(session) = session {
        response
            .headers_mut()
            .insert("mcp-session-id", HeaderValue::from_static(session));
    }
    response
}

async fn handle_delete(State(state): State<Arc<MockState>>) -> Response {
    let gate = state.delete_gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.wait().await;
    }
    StatusCode::OK.into_response()
}

async fn poll_until_notified<F>(fut: &mut std::pin::Pin<&mut F>, notify: &Notify)
where
    F: std::future::Future<Output = Result<(), McpError>>,
{
    tokio::select! {
        result = fut.as_mut() => panic!("connect returned early: {result:?}"),
        () = notify.notified() => {}
    }
}

#[test]
fn a_page_to_visit_is_an_answer_of_a_healthy_server() {
    let page = McpError::UrlElicitationRequired {
        message: "Sign in first".to_owned(),
        data: None,
    };
    assert!(matches!(health_for_error(&page), CallHealth::Healthy));
    assert!(matches!(
        health_for_error(&McpError::Timeout(Duration::from_secs(1))),
        CallHealth::TransientFailure(_)
    ));
}

#[tokio::test]
async fn dropped_connect_mid_handshake_resets_connecting_and_allows_retry() {
    let server = MockServer::start().await;
    let manager = McpManager::new();
    let mut changes = manager.subscribe_changes();

    let gate = server.gate_attempt("hang", None);
    manager
        .upsert_server(server.config("srv", Some("hang")))
        .await;
    let _ = changes.borrow_and_update();

    {
        let connect = manager.connect("srv");
        tokio::pin!(connect);
        poll_until_notified(&mut connect, &gate.entered).await;
        assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));
        assert!(changes.has_changed().unwrap());
        let _ = changes.borrow_and_update();
    }

    assert_eq!(manager.status("srv"), Some(McpServerStatus::Disconnected));
    assert!(changes.has_changed().unwrap());

    server.clear_attempt("hang");
    manager.connect("srv").await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );
}

#[tokio::test]
async fn dropped_connect_during_previous_close_resets_connecting_and_allows_retry() {
    let server = MockServer::start().await;
    let manager = McpManager::new();

    manager.upsert_server(server.config("srv", None)).await;
    manager.connect("srv").await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );

    let delete_gate = server.gate_delete();
    {
        let reconnect = manager.connect("srv");
        tokio::pin!(reconnect);
        poll_until_notified(&mut reconnect, &delete_gate.entered).await;
        assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));
    }

    assert_eq!(manager.status("srv"), Some(McpServerStatus::Disconnected));
    server.clear_delete_gate();

    manager.connect("srv").await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );
}

#[tokio::test]
async fn stale_connect_guard_does_not_clear_newer_attempt() {
    let server = MockServer::start().await;
    let manager = McpManager::new();

    let gate_1 = server.gate_attempt("a1", None);
    let gate_2 = server.gate_attempt("a2", None);

    manager
        .upsert_server(server.config("srv", Some("a1")))
        .await;
    let mut connect_1 = Box::pin(manager.connect("srv"));
    poll_until_notified(&mut connect_1.as_mut(), &gate_1.entered).await;
    assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));

    manager
        .upsert_server(server.config("srv", Some("a2")))
        .await;
    assert_eq!(manager.status("srv"), Some(McpServerStatus::Disconnected));

    let connect_2 = manager.connect("srv");
    tokio::pin!(connect_2);
    poll_until_notified(&mut connect_2, &gate_2.entered).await;
    assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));

    let mut changes = manager.subscribe_changes();
    let _ = changes.borrow_and_update();
    drop(connect_1);

    assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));
    assert!(!changes.has_changed().unwrap());
    let err = manager.connect("srv").await.unwrap_err();
    assert!(matches!(err, McpError::Protocol(_)), "unexpected: {err:?}");

    gate_2.release();
    connect_2.await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );
}

#[tokio::test]
async fn stale_connect_completion_does_not_clobber_newer_attempt() {
    let server = MockServer::start().await;
    let manager = McpManager::new();

    let fail_gate = server.gate_attempt("a1-fail", Some(StatusCode::INTERNAL_SERVER_ERROR));
    let gate_2 = server.gate_attempt("a2-ok", None);

    manager
        .upsert_server(server.config("srv", Some("a1-fail")))
        .await;
    let mut connect_1 = Box::pin(manager.connect("srv"));
    poll_until_notified(&mut connect_1.as_mut(), &fail_gate.entered).await;

    manager
        .upsert_server(server.config("srv", Some("a2-ok")))
        .await;
    let connect_2 = manager.connect("srv");
    tokio::pin!(connect_2);
    poll_until_notified(&mut connect_2, &gate_2.entered).await;

    fail_gate.release();
    assert!(connect_1.await.is_err());

    assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));
    assert_eq!(manager.consecutive_failures("srv"), 0);

    gate_2.release();
    connect_2.await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );
    assert_eq!(manager.consecutive_failures("srv"), 0);

    // Normal error path still records consecutive_failures and Error status.
    let err_gate = server.gate_attempt("err", Some(StatusCode::INTERNAL_SERVER_ERROR));
    err_gate.release();
    manager
        .upsert_server(server.config("srv", Some("err")))
        .await;
    assert!(manager.connect("srv").await.is_err());
    assert!(matches!(
        manager.status("srv"),
        Some(McpServerStatus::Error(_))
    ));
    assert_eq!(manager.consecutive_failures("srv"), 1);

    // Normal success path resets consecutive_failures without upsert_server.
    server.clear_attempt("err");
    manager.connect("srv").await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );
    assert_eq!(manager.consecutive_failures("srv"), 0);
}

#[tokio::test]
async fn connect_guard_resets_connecting_when_servers_mutex_is_poisoned() {
    let server = MockServer::start().await;
    let manager = McpManager::new();
    let gate = server.gate_attempt("poison", None);
    manager
        .upsert_server(server.config("srv", Some("poison")))
        .await;

    {
        let connect = manager.connect("srv");
        tokio::pin!(connect);
        poll_until_notified(&mut connect, &gate.entered).await;
        assert_eq!(manager.status("srv"), Some(McpServerStatus::Connecting));

        let inner = Arc::clone(&manager.inner);
        let result = std::thread::spawn(move || {
            let _guard = inner.servers.lock().unwrap();
            panic!("poison servers mutex");
        })
        .join();
        assert!(result.is_err());
        assert!(manager.inner.servers.is_poisoned());
    }

    assert_eq!(manager.status("srv"), Some(McpServerStatus::Disconnected));
    server.clear_attempt("poison");
    manager.connect("srv").await.unwrap();
    assert_eq!(
        manager.status("srv"),
        Some(McpServerStatus::Connected { tool_count: 0 })
    );
}
