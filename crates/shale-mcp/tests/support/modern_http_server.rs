//! In-process Streamable HTTP server for the stateless `2026-07-28` protocol.
//!
//! It enforces the parts of the revision a client can get wrong: required
//! `_meta` fields, headers that mirror the body, and the absence of sessions.
//! With `legacy` set it also serves `initialize`, so tests can switch a running
//! server from one era to the other.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::tools;

const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

pub struct ModernState {
    /// Versions the server accepts and advertises.
    pub supported: Mutex<Vec<String>>,
    /// Serve requests without a declared version under legacy rules.
    pub legacy: AtomicBool,
    /// Expect `region` in the `Mcp-Param-Zone` header instead of `-Region`.
    pub renamed_header: AtomicBool,
    /// Reject `subscriptions/listen` as an unknown method.
    pub refuse_subscriptions: AtomicBool,
    /// Answer `subscriptions/listen` with a plain `403`, like a gateway that
    /// allows only some methods.
    pub forbid_subscriptions: AtomicBool,
    pub extra_tool: AtomicBool,
    /// Answers everything with a plain `404`, like a proxy without a backend.
    pub outage: AtomicBool,
    /// Answers the next `server/discover` with `429`.
    pub throttle_next_probe: AtomicBool,
    /// Closes the event stream of the next `tools/list` before the reply.
    pub break_next_list: AtomicBool,
    /// With `legacy` off, refuse requests without a declared version with this
    /// error code and no list of versions. 0 sends the usual error.
    pub legacy_refusal_code: AtomicI64,
    /// Refuse every request except `initialize` that has no session id, and
    /// everything modern, with `400` and `-32000`.
    pub sessions_only: AtomicBool,
    /// Number of subscription streams currently held open by clients.
    pub open_streams: AtomicUsize,
    /// Wakes subscription streams: `true` announces a change, `false` drops
    /// the connection without a response.
    streams: broadcast::Sender<bool>,
    log: Mutex<Vec<String>>,
}

/// Counts one open subscription stream until the client or server closes it.
struct OpenStream(Arc<ModernState>);

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.0.open_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ModernState {
    pub fn announce_tool_change(&self) {
        let _ = self.streams.send(true);
    }

    pub fn drop_streams(&self) {
        let _ = self.streams.send(false);
    }

    fn record(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    pub fn count(&self, needle: &str) -> usize {
        self.log_lines()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    fn region_header(&self) -> &'static str {
        if self.renamed_header.load(Ordering::SeqCst) {
            "Zone"
        } else {
            "Region"
        }
    }
}

pub struct ModernHttpServer {
    pub addr: SocketAddr,
    pub state: Arc<ModernState>,
    task: tokio::task::JoinHandle<()>,
}

impl ModernHttpServer {
    pub async fn start(supported: &[&str]) -> Self {
        let state = Arc::new(ModernState {
            supported: Mutex::new(supported.iter().map(|v| (*v).to_owned()).collect()),
            legacy: AtomicBool::new(false),
            renamed_header: AtomicBool::new(false),
            refuse_subscriptions: AtomicBool::new(false),
            forbid_subscriptions: AtomicBool::new(false),
            extra_tool: AtomicBool::new(false),
            outage: AtomicBool::new(false),
            throttle_next_probe: AtomicBool::new(false),
            break_next_list: AtomicBool::new(false),
            legacy_refusal_code: AtomicI64::new(0),
            sessions_only: AtomicBool::new(false),
            open_streams: AtomicUsize::new(0),
            streams: broadcast::channel(16).0,
            log: Mutex::new(Vec::new()),
        });
        let app = Router::new()
            .route("/mcp", any(endpoint))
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
}

impl Drop for ModernHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn reply(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn endpoint(
    State(state): State<Arc<ModernState>>,
    http_method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if http_method != Method::POST {
        state.record(format!("{http_method}"));
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = message["method"].as_str().unwrap_or("-").to_owned();
    let Some(id) = message.get("id").cloned() else {
        state.record(format!("notification {method}"));
        return StatusCode::ACCEPTED.into_response();
    };
    if state.outage.load(Ordering::SeqCst) {
        state.record(format!("outage {method}"));
        return StatusCode::NOT_FOUND.into_response();
    }
    if method == "server/discover" && state.throttle_next_probe.swap(false, Ordering::SeqCst) {
        state.record("throttled server/discover".into());
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let params = &message["params"];
    let error = |status: StatusCode, code: i64, text: &str, data: Value| {
        state.record(format!("rejected {method}: {text}"));
        reply(
            status,
            &json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": code, "message": text, "data": data}}),
        )
    };
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let supported = state.supported.lock().unwrap().clone();

    if state.sessions_only.load(Ordering::SeqCst)
        && method != "initialize"
        && header("mcp-session-id").is_none()
    {
        let text = "Bad Request: Mcp-Session-Id header is required";
        return error(StatusCode::BAD_REQUEST, -32000, text, Value::Null);
    }
    let Some(version) = params["_meta"][PROTOCOL_VERSION_KEY].as_str() else {
        let code = state.legacy_refusal_code.load(Ordering::SeqCst);
        if code != 0 {
            return error(
                StatusCode::BAD_REQUEST,
                code,
                "Invalid request",
                Value::Null,
            );
        }
        if !state.legacy.load(Ordering::SeqCst) {
            let data = json!({"supported": supported, "requested": "legacy"});
            return error(
                StatusCode::BAD_REQUEST,
                -32022,
                "Unsupported protocol version",
                data,
            );
        }
        state.record(format!("legacy {method}"));
        let mut response = respond(&state, &method, &id, params).await;
        if method == "initialize" && state.sessions_only.load(Ordering::SeqCst) {
            let session = axum::http::HeaderValue::from_static("sess-1");
            response.headers_mut().insert("mcp-session-id", session);
        }
        return response;
    };
    if !supported.iter().any(|v| v == version) {
        let data = json!({"supported": supported, "requested": version});
        return error(
            StatusCode::BAD_REQUEST,
            -32022,
            "Unsupported protocol version",
            data,
        );
    }
    if header("mcp-protocol-version") != Some(version) || header("mcp-method") != Some(&method) {
        return error(
            StatusCode::BAD_REQUEST,
            -32020,
            "Header mismatch",
            Value::Null,
        );
    }
    if !params["_meta"][CAPABILITIES_KEY].is_object() || header("mcp-session-id").is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            -32602,
            "Invalid params",
            Value::Null,
        );
    }
    if method == "tools/call" {
        let region = params["arguments"]["region"].as_str();
        let region_header = format!("mcp-param-{}", state.region_header().to_ascii_lowercase());
        if header("mcp-name") != params["name"].as_str() || header(&region_header) != region {
            return error(
                StatusCode::BAD_REQUEST,
                -32020,
                "Header mismatch",
                Value::Null,
            );
        }
    }
    state.record(format!("modern {method}"));
    if method == "subscriptions/listen" && state.forbid_subscriptions.load(Ordering::SeqCst) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if method == "subscriptions/listen" && !state.refuse_subscriptions.load(Ordering::SeqCst) {
        return subscription_stream(&state, &id, &params["notifications"]);
    }
    if method == "tools/list" && state.break_next_list.swap(false, Ordering::SeqCst) {
        // An event id does not make a modern stream resumable.
        let body = "id: 1\ndata:\n\n";
        return ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response();
    }
    respond(&state, &method, &id, params).await
}

fn subscription_stream(state: &Arc<ModernState>, id: &Value, filter: &Value) -> Response {
    let meta = json!({"io.modelcontextprotocol/subscriptionId": id});
    let event = |message: Value| format!("data: {message}\n\n");
    let acknowledged = event(json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": {"_meta": meta, "notifications": filter}
    }));
    let changed = event(json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed",
        "params": {"_meta": meta}
    }));
    state.open_streams.fetch_add(1, Ordering::SeqCst);
    let open = OpenStream(Arc::clone(state));
    let commands = state.streams.subscribe();
    let body = futures::stream::unfold(
        (Some(acknowledged), commands, open),
        move |(first, mut commands, open)| {
            let changed = changed.clone();
            async move {
                let text = match first {
                    Some(text) => text,
                    None if commands.recv().await == Ok(true) => changed,
                    None => return None,
                };
                Some((
                    Ok::<_, std::convert::Infallible>(text),
                    (None, commands, open),
                ))
            }
        },
    );
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(body),
    )
        .into_response()
}

async fn respond(state: &ModernState, method: &str, id: &Value, params: &Value) -> Response {
    let mut result = match method {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "switchable", "version": "0.1.0"}
        }),
        "server/discover" => json!({
            "supportedVersions": *state.supported.lock().unwrap(),
            "capabilities": {"tools": {"listChanged": true}},
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "modern-http", "version": "0"}}
        }),
        "tools/list" => json!({"tools": [
            {
                "name": "query",
                "description": "Echoes the region",
                "inputSchema": {"type": "object", "properties": {
                    "region": {"type": "string", "x-mcp-header": state.region_header()}
                }}
            },
            {
                "name": "slow",
                "description": "Never finishes in time",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "invalid_annotation",
                "description": "Must be hidden from modern HTTP clients",
                "inputSchema": {"type": "object", "properties": {
                    "ratio": {"type": "number", "x-mcp-header": "Ratio"}
                }}
            }
        ]}),
        "tools/call" => {
            state.record(format!(
                "executed {}",
                params["name"].as_str().unwrap_or("")
            ));
            if params["name"] == "slow" {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            tools::text_result(format!("region={}", params["arguments"]["region"]))
        }
        _ => {
            return reply(
                StatusCode::NOT_FOUND,
                &json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32601, "message": "Method not found"}}),
            );
        }
    };
    if method == "tools/list" && state.extra_tool.load(Ordering::SeqCst) {
        result["tools"]
            .as_array_mut()
            .unwrap()
            .push(tools::extra_tool_spec());
    }
    result["resultType"] = json!("complete");
    reply(
        StatusCode::OK,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}
