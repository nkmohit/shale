//! In-process Streamable HTTP server for the stateless `2026-07-28` protocol.
//!
//! It enforces the parts of the revision a client can get wrong: required
//! `_meta` fields, headers that mirror the body, and the absence of sessions.
//! With `legacy` set it also serves `initialize`, so tests can switch a running
//! server from one era to the other.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};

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
    log: Mutex<Vec<String>>,
}

impl ModernState {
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

    let Some(version) = params["_meta"][PROTOCOL_VERSION_KEY].as_str() else {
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
        return respond(&state, &method, &id, params).await;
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
    respond(&state, &method, &id, params).await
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
            "capabilities": {"tools": {}},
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
    result["resultType"] = json!("complete");
    reply(
        StatusCode::OK,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}
