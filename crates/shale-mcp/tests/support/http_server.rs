//! In-process Streamable HTTP MCP test server (axum).
//!
//! * `initialize` → JSON + `Mcp-Session-Id`
//! * `tools/list` → JSON
//! * `tools/call` → `text/event-stream` with an embedded notification, a
//!   server `ping` request, and finally the response
//! * notifications / client responses → `202 Accepted`
//! * unknown or expired sessions → `404`; no session id, or a session whose
//!   handshake was not completed → `400`
//! * everything during [`TestHttpServer::begin_outage`] → the chosen status
//! * `GET` with `Last-Event-ID` → the rest of a `tools/call` stream that one of
//!   the `drop_*` tools closed early
//! * `GET` without it → the standalone server stream when
//!   [`ServerState::offer_server_stream`] is set, otherwise `405`

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::tools;

pub struct ServerState {
    sessions: Mutex<HashSet<String>>,
    /// Sessions for which `notifications/initialized` has not arrived.
    uninitialized: Mutex<HashSet<String>>,
    /// Answers the next `notifications/initialized` with `503`.
    pub refuse_next_initialized: AtomicBool,
    /// Status given to every request while the server is "down", or 0.
    outage_status: AtomicU16,
    session_counter: AtomicUsize,
    pub init_count: AtomicUsize,
    pub tool_calls: AtomicUsize,
    pub redirect_target_hits: AtomicUsize,
    pub log: Mutex<Vec<String>>,
    pub required_auth: Option<String>,
    pub root: PathBuf,
    /// When set, `DELETE` logs `DELETE hang` and does not answer. Used to hold
    /// `client.close()` open after a fatal `tools/call`.
    pub hang_delete: AtomicBool,
    /// The only protocol version the server speaks.
    pub protocol_version: Mutex<&'static str>,
    /// Answers `initialize` for any other version than `protocol_version` with
    /// this status and body instead of offering its own version.
    pub initialize_refusal: Mutex<Option<(StatusCode, Value)>>,
    /// Replies of `drop_*` tool calls, delivered to a resuming `GET`.
    undelivered_replies: Mutex<HashMap<String, Value>>,
    /// Advertises `tools.listChanged` and serves the standalone `GET` stream.
    pub offer_server_stream: AtomicBool,
    /// Advertises `tools.listChanged` but answers `GET` with `405`.
    pub advertise_list_changed: AtomicBool,
    /// Status given to every `GET`, like a server without a `GET` route, or 0.
    pub get_status: AtomicU16,
    /// Works without session ids.
    pub sessionless: AtomicBool,
    /// Milliseconds between opening a session and answering `initialize`.
    pub initialize_delay_ms: AtomicUsize,
    server_stream: Mutex<Option<mpsc::UnboundedSender<String>>>,
    /// Name of a tool listed in addition to the fixed ones.
    pub added_tool: Mutex<Option<String>>,
}

impl ServerState {
    fn record(&self, line: String) {
        self.log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line);
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn log_contains(&self, needle: &str) -> bool {
        self.log_lines().iter().any(|l| l.contains(needle))
    }
}

pub struct TestHttpServer {
    pub addr: SocketAddr,
    pub state: Arc<ServerState>,
    task: tokio::task::JoinHandle<()>,
}

impl TestHttpServer {
    pub async fn start(root: PathBuf, required_auth: Option<&str>) -> Self {
        let state = Arc::new(ServerState {
            sessions: Mutex::new(HashSet::new()),
            uninitialized: Mutex::new(HashSet::new()),
            refuse_next_initialized: AtomicBool::new(false),
            outage_status: AtomicU16::new(0),
            session_counter: AtomicUsize::new(0),
            init_count: AtomicUsize::new(0),
            tool_calls: AtomicUsize::new(0),
            redirect_target_hits: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
            required_auth: required_auth.map(str::to_owned),
            root,
            hang_delete: AtomicBool::new(false),
            protocol_version: Mutex::new("2025-03-26"),
            initialize_refusal: Mutex::new(None),
            undelivered_replies: Mutex::new(HashMap::new()),
            offer_server_stream: AtomicBool::new(false),
            advertise_list_changed: AtomicBool::new(false),
            get_status: AtomicU16::new(0),
            sessionless: AtomicBool::new(false),
            initialize_delay_ms: AtomicUsize::new(0),
            server_stream: Mutex::new(None),
            added_tool: Mutex::new(None),
        });
        let app = Router::new()
            .route("/mcp", any(mcp_endpoint))
            .route("/redirect", post(redirect))
            .route("/landing", any(landing))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { addr, state, task }
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn redirect_url(&self) -> String {
        format!("http://{}/redirect", self.addr)
    }

    /// Writes raw SSE text to the open standalone server stream.
    pub fn send_on_server_stream(&self, text: &str) {
        self.state
            .server_stream
            .lock()
            .unwrap()
            .as_ref()
            .expect("server stream is open")
            .send(text.to_owned())
            .expect("client is reading the server stream");
    }

    /// Ends the open standalone server stream from the server side.
    pub fn end_server_stream(&self) {
        self.state.server_stream.lock().unwrap().take();
    }

    pub fn add_tool(&self, name: &str) {
        *self.state.added_tool.lock().unwrap() = Some(name.to_owned());
    }

    /// Closes the server stream and answers everything with `status`, like a
    /// proxy whose backend is gone.
    pub fn begin_outage(&self, status: StatusCode) {
        self.state
            .outage_status
            .store(status.as_u16(), Ordering::SeqCst);
        self.end_server_stream();
    }

    pub fn end_outage(&self) {
        self.state.outage_status.store(0, Ordering::SeqCst);
    }

    pub fn open_sessions(&self) -> usize {
        self.state.sessions.lock().unwrap().len()
    }

    /// Forgets every session so the next request gets `404`.
    pub fn expire_sessions(&self) {
        self.state
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn redirect(State(state): State<Arc<ServerState>>) -> Response {
    state.record("redirect hit".into());
    let mut headers = HeaderMap::new();
    headers.insert(header::LOCATION, HeaderValue::from_static("/landing"));
    (StatusCode::TEMPORARY_REDIRECT, headers).into_response()
}

async fn landing(State(state): State<Arc<ServerState>>) -> Response {
    state.redirect_target_hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::OK.into_response()
}

fn json_response(
    status: StatusCode,
    extra: Option<(&'static str, String)>,
    body: &Value,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some((name, value)) = extra {
        headers.insert(name, HeaderValue::from_str(&value).unwrap());
    }
    (status, headers, body.to_string()).into_response()
}

fn sse_response(events: &[Value]) -> Response {
    let mut body = String::from(": stream opened\r\n\r\n");
    for event in events {
        body.push_str(&format!("event: message\r\ndata: {event}\r\n\r\n"));
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    (StatusCode::OK, headers, body).into_response()
}

fn event_stream(body: Body) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

/// Logs when the client's side of the standalone stream goes away.
struct LogOnDrop(Arc<ServerState>);

impl Drop for LogOnDrop {
    fn drop(&mut self) {
        self.0.record("server stream closed".into());
    }
}

fn handle_get(state: &Arc<ServerState>, headers: &HeaderMap, session: Option<String>) -> Response {
    let last_event_id = header_str(headers, "last-event-id").unwrap_or("");
    state.record(format!(
        "GET session={} proto={} accept={} last-event-id={last_event_id}",
        session.clone().unwrap_or_default(),
        header_str(headers, "mcp-protocol-version").unwrap_or("-"),
        header_str(headers, "accept").unwrap_or("-"),
    ));
    if let Ok(status) = StatusCode::from_u16(state.get_status.load(Ordering::SeqCst)) {
        return status.into_response();
    }
    let known = session.is_some_and(|s| state.sessions.lock().unwrap().contains(&s));
    if !known {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(call) = last_event_id.strip_prefix("start-") {
        // Still running: answer with a new resume point and close again.
        return event_stream(Body::from(format!("id: poll-{call}\ndata:\n\n")));
    }
    if let Some(call) = last_event_id.strip_prefix("poll-") {
        return match state.undelivered_replies.lock().unwrap().remove(call) {
            Some(reply) => sse_response(&[reply]),
            None => StatusCode::BAD_REQUEST.into_response(),
        };
    }
    if last_event_id.starts_with("no-get-") || !state.offer_server_stream.load(Ordering::SeqCst) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    *state.server_stream.lock().unwrap() = Some(tx);
    let guard = LogOnDrop(Arc::clone(state));
    let messages = stream::unfold((rx, guard), |(mut rx, guard)| async move {
        let text = rx.recv().await?;
        Some((Ok::<_, Infallible>(text), (rx, guard)))
    });
    event_stream(Body::from_stream(messages))
}

/// Starts a `tools/call` stream that ends before the reply. The reply is kept
/// for a resuming `GET`.
fn dropped_call_response(state: &ServerState, name: &str, id: &Value, reply: Value) -> Response {
    state
        .undelivered_replies
        .lock()
        .unwrap()
        .insert(id.to_string(), reply);
    match name {
        // The connection breaks without a proper end of the body.
        "drop_connection" => {
            let priming = format!("id: start-{id}\nretry: 150\ndata:\n\n");
            let chunks = stream::iter([Ok(priming)]).chain(stream::once(async {
                // Lets the first chunk reach the client before the abort.
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(io::Error::other("connection dropped"))
            }));
            event_stream(Body::from_stream(chunks))
        }
        // The connection closes without any answer to the `POST`.
        "drop_before_answer" => std::panic::resume_unwind(Box::new("connection dropped")),
        "drop_json_body" => {
            let chunks = stream::iter([Ok("{\"jsonrpc\":")]).chain(stream::once(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(io::Error::other("connection dropped"))
            }));
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from_stream(chunks),
            )
                .into_response()
        }
        "drop_into_outage" => {
            state
                .outage_status
                .store(StatusCode::SERVICE_UNAVAILABLE.as_u16(), Ordering::SeqCst);
            event_stream(Body::from(format!("id: start-{id}\nretry: 10\ndata:\n\n")))
        }
        "drop_without_event_id" => event_stream(Body::from("retry: 10\ndata:\n\n")),
        "drop_without_get" => {
            event_stream(Body::from(format!("id: no-get-{id}\nretry: 10\ndata:\n\n")))
        }
        "drop_and_expire_session" => {
            state.sessions.lock().unwrap().clear();
            event_stream(Body::from(format!("id: start-{id}\nretry: 10\ndata:\n\n")))
        }
        _ => event_stream(Body::from(format!("id: start-{id}\nretry: 150\ndata:\n\n"))),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn mcp_endpoint(
    State(state): State<Arc<ServerState>>,
    method: axum::http::Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Ok(status) = StatusCode::from_u16(state.outage_status.load(Ordering::SeqCst)) {
        let message = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        let rpc_method = message.get("method").and_then(Value::as_str);
        state.record(format!("outage {method} {}", rpc_method.unwrap_or("-")));
        return status.into_response();
    }
    if let Some(expected) = &state.required_auth
        && header_str(&headers, "authorization") != Some(expected.as_str())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let session = header_str(&headers, "mcp-session-id").map(str::to_owned);
    match method {
        axum::http::Method::DELETE => {
            if state.hang_delete.load(Ordering::SeqCst) {
                state.record("DELETE hang".into());
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            state.record(format!(
                "DELETE session={}",
                session.clone().unwrap_or_default()
            ));
            if let Some(session) = session {
                state
                    .sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&session);
            }
            StatusCode::OK.into_response()
        }
        axum::http::Method::GET => handle_get(&state, &headers, session),
        axum::http::Method::POST => handle_post(&state, &headers, session, &body).await,
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn handle_post(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    session: Option<String>,
    body: &Bytes,
) -> Response {
    let accept = header_str(headers, "accept").unwrap_or("");
    if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    if header_str(headers, "content-type") != Some("application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Ok(message) = serde_json::from_slice::<Value>(body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let id = message.get("id").cloned();
    let proto = header_str(headers, "mcp-protocol-version")
        .unwrap_or("-")
        .to_owned();

    let sessionless = state.sessionless.load(Ordering::SeqCst);
    if !sessionless && method.as_deref() != Some("initialize") {
        if session.is_none() {
            state.record(format!(
                "{} rejected: no session id",
                method.clone().unwrap_or_default()
            ));
            return StatusCode::BAD_REQUEST.into_response();
        }
        let known = session.as_ref().is_some_and(|s| {
            state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(s)
        });
        if !known {
            state.record(format!(
                "{} rejected: unknown session",
                method.clone().unwrap_or_default()
            ));
            return StatusCode::NOT_FOUND.into_response();
        }
        let mut uninitialized = state.uninitialized.lock().unwrap();
        let session = session.as_deref().unwrap_or_default();
        if method.as_deref() == Some("notifications/initialized") {
            if state.refuse_next_initialized.swap(false, Ordering::SeqCst) {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            uninitialized.remove(session);
        } else if id.is_some() && uninitialized.contains(session) {
            state.record("rejected: session not initialized".into());
            return StatusCode::BAD_REQUEST.into_response();
        }
    }

    match (method, id) {
        (None, Some(id)) => {
            state.record(format!(
                "client-response {}",
                id.to_string().trim_matches('"')
            ));
            StatusCode::ACCEPTED.into_response()
        }
        (Some(method), None) => {
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            state.record(format!("notification {method} proto={proto} {params}"));
            StatusCode::ACCEPTED.into_response()
        }
        (Some(method), Some(id)) => {
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            state.record(format!("request {method} proto={proto}"));
            handle_request(state, &method, &id, &params).await
        }
        (None, None) => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn handle_request(
    state: &Arc<ServerState>,
    method: &str,
    id: &Value,
    params: &Value,
) -> Response {
    let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    match method {
        "initialize" => {
            state.init_count.fetch_add(1, Ordering::SeqCst);
            state.record(format!(
                "requested version {}",
                params["protocolVersion"].as_str().unwrap_or("-")
            ));
            let refusal = state.initialize_refusal.lock().unwrap().clone();
            if let Some((status, body)) = refusal
                && params["protocolVersion"] != *state.protocol_version.lock().unwrap()
            {
                return json_response(status, None, &body);
            }
            let n = state.session_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let session = format!("sess-{n}");
            state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session.clone());
            state.uninitialized.lock().unwrap().insert(session.clone());
            let delay = state.initialize_delay_ms.load(Ordering::SeqCst) as u64;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let list_changed = state.offer_server_stream.load(Ordering::SeqCst)
                || state.advertise_list_changed.load(Ordering::SeqCst);
            let tools = if list_changed {
                json!({"listChanged": true})
            } else {
                json!({})
            };
            json_response(
                StatusCode::OK,
                (!state.sessionless.load(Ordering::SeqCst)).then_some(("mcp-session-id", session)),
                &reply(json!({
                    "protocolVersion": *state.protocol_version.lock().unwrap(),
                    "capabilities": {"tools": tools},
                    "serverInfo": {"name": "shale-http-reference", "version": "0.1.0"}
                })),
            )
        }
        "tools/list" => {
            let mut specs = tools::tool_specs();
            specs.push(json!({
                "name": "huge_body",
                "description": "Returns a >4 MiB JSON body to verify body capping.",
                "inputSchema": {"type": "object", "properties": {}}
            }));
            specs.push(json!({
                "name": "unauthorized",
                "description": "Returns 401 so the client treats the call as fatal and closes.",
                "inputSchema": {"type": "object", "properties": {}}
            }));
            let dropping = [
                "drop_stream",
                "drop_connection",
                "drop_without_event_id",
                "drop_without_get",
                "drop_and_expire_session",
                "drop_into_outage",
                "drop_before_answer",
                "drop_json_body",
            ];
            let added = state.added_tool.lock().unwrap().clone();
            for name in dropping.into_iter().map(str::to_owned).chain(added) {
                specs.push(json!({
                    "name": name,
                    "description": "Test-only tool.",
                    "inputSchema": {"type": "object", "properties": {}}
                }));
            }
            json_response(StatusCode::OK, None, &reply(json!({"tools": specs})))
        }
        "ping" => json_response(StatusCode::OK, None, &reply(json!({}))),
        "tools/call" => {
            state.tool_calls.fetch_add(1, Ordering::SeqCst);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            state.record(format!("tools/call {name} id={id}"));
            let result = match name {
                "huge_body" => {
                    let text = "x".repeat(5 * 1024 * 1024);
                    return json_response(StatusCode::OK, None, &reply(tools::text_result(text)));
                }
                "sleep" => {
                    let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(0);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    tools::text_result("slept")
                }
                dropped if dropped.starts_with("drop_") => {
                    let result = reply(tools::text_result("finished after the drop"));
                    return dropped_call_response(state, dropped, id, result);
                }
                "unauthorized" => {
                    state.hang_delete.store(true, Ordering::SeqCst);
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                other => match tools::call_sync_tool(&state.root, other, &args) {
                    Some(Ok(result)) => result,
                    Some(Err(message)) => {
                        return json_response(
                            StatusCode::OK,
                            None,
                            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": message}}),
                        );
                    }
                    None => tools::error_result(format!("unsupported tool {other}")),
                },
            };
            sse_response(&[
                json!({"jsonrpc": "2.0", "method": "notifications/message",
                       "params": {"level": "info", "data": "working"}}),
                json!({"jsonrpc": "2.0", "id": "http-ping-1", "method": "ping"}),
                reply(result),
            ])
        }
        _ => json_response(
            StatusCode::OK,
            None,
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}),
        ),
    }
}
