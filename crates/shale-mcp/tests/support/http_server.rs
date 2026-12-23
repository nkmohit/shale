//! In-process Streamable HTTP MCP test server (axum).
//!
//! * `initialize` → JSON + `Mcp-Session-Id`
//! * `tools/list` → JSON
//! * `tools/call` → `text/event-stream` with an embedded notification, a
//!   server `ping` request, and finally the response
//! * notifications / client responses → `202 Accepted`
//! * unknown or expired sessions → `404`

#![allow(dead_code)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use serde_json::{Value, json};

use super::tools;

pub struct ServerState {
    sessions: Mutex<HashSet<String>>,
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
            session_counter: AtomicUsize::new(0),
            init_count: AtomicUsize::new(0),
            tool_calls: AtomicUsize::new(0),
            redirect_target_hits: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
            required_auth: required_auth.map(str::to_owned),
            root,
            hang_delete: AtomicBool::new(false),
            protocol_version: Mutex::new("2025-03-26"),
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

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn mcp_endpoint(
    State(state): State<Arc<ServerState>>,
    method: axum::http::Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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

    if method.as_deref() != Some("initialize") {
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
            let n = state.session_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let session = format!("sess-{n}");
            state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session.clone());
            json_response(
                StatusCode::OK,
                Some(("mcp-session-id", session)),
                &reply(json!({
                    "protocolVersion": *state.protocol_version.lock().unwrap(),
                    "capabilities": {"tools": {}},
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
