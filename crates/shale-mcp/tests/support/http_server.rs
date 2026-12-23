//! In-process Streamable HTTP MCP test server (axum).
//!
//! * `initialize` → JSON + `Mcp-Session-Id`
//! * `tools/list` → JSON
//! * `tools/call` → `text/event-stream` with an embedded notification, a
//!   server `ping` request, and finally the response
//! * notifications / client responses → `202 Accepted`
//! * unknown or expired sessions → `404`
//!
//! [`TestHttpServer::start_oauth`] adds a mock OAuth 2.1 authorization server
//! on the same port and requires its tokens on `/mcp`.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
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
    pub oauth: Option<OAuthMock>,
}

/// Knobs and recordings of the mock authorization server. The defaults behave
/// like a correct server; tests change one thing at a time.
#[derive(Default)]
pub struct OAuthMock {
    /// `scope` in the `401` challenge.
    pub challenge_scope: Mutex<Option<String>>,
    /// Omit `resource_metadata` so the client must probe the well-known path.
    pub hide_resource_metadata: AtomicBool,
    /// Overrides for individual metadata fields; `null` removes the field.
    pub resource_metadata: Mutex<Value>,
    pub server_metadata: Mutex<Value>,
    /// `iss` sent with the authorization response instead of the real issuer.
    pub response_issuer: Mutex<Option<String>>,
    pub omit_response_issuer: AtomicBool,
    /// Lifetime reported for new access tokens.
    pub expires_in: AtomicUsize,
    /// Refuse the `refresh_token` grant with `invalid_grant`.
    pub reject_refresh: AtomicBool,
    /// Tools that answer `403 insufficient_scope` until this scope is granted.
    pub tool_scope: Mutex<Option<String>>,
    /// Access token to granted scope.
    valid_tokens: Mutex<HashMap<String, String>>,
    refresh_tokens: Mutex<HashMap<String, String>>,
    /// Authorization code to its request parameters.
    codes: Mutex<HashMap<String, HashMap<String, String>>>,
    counter: AtomicUsize,
    pub registrations: Mutex<Vec<Value>>,
    pub authorize_requests: Mutex<Vec<HashMap<String, String>>>,
    pub token_requests: Mutex<Vec<HashMap<String, String>>>,
    /// `Authorization` headers seen on `/mcp`.
    pub bearer_headers: Mutex<Vec<Option<String>>>,
}

impl OAuthMock {
    /// Makes every issued access token invalid, as if it had been revoked.
    pub fn revoke_access_tokens(&self) {
        locked(&self.valid_tokens).clear();
    }

    pub fn token_grants(&self) -> Vec<String> {
        locked(&self.token_requests)
            .iter()
            .map(|form| form["grant_type"].clone())
            .collect()
    }
}

pub fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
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
        Self::start_with(root, required_auth, None).await
    }

    /// Starts a server that only accepts tokens from its own mock
    /// authorization server.
    pub async fn start_oauth(root: PathBuf) -> Self {
        let mock = OAuthMock {
            expires_in: AtomicUsize::new(3600),
            ..OAuthMock::default()
        };
        Self::start_with(root, None, Some(mock)).await
    }

    pub fn oauth(&self) -> &OAuthMock {
        self.state.oauth.as_ref().expect("started with start_oauth")
    }

    pub fn issuer(&self) -> String {
        format!("http://{}", self.addr)
    }

    async fn start_with(
        root: PathBuf,
        required_auth: Option<&str>,
        oauth: Option<OAuthMock>,
    ) -> Self {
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
            oauth,
        });
        let app = Router::new()
            .route("/mcp", any(mcp_endpoint))
            .route("/redirect", post(redirect))
            .route("/landing", any(landing))
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(server_metadata),
            )
            .route("/register", post(register))
            .route("/authorize", get(authorize))
            .route("/token", post(token))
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
    if let Some(oauth) = &state.oauth
        && let Some(refusal) = oauth_refusal(oauth, &headers, &body)
    {
        return refusal;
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
                    "protocolVersion": "2025-03-26",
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

// ---- mock authorization server ---------------------------------------------

fn base_url(headers: &HeaderMap) -> String {
    format!("http://{}", header_str(headers, "host").unwrap_or(""))
}

/// Applies `overrides` to `document`, removing fields set to `null`.
fn with_overrides(mut document: Value, overrides: &Value) -> Response {
    for (key, value) in overrides.as_object().into_iter().flatten() {
        if value.is_null() {
            document.as_object_mut().unwrap().remove(key);
        } else {
            document[key] = value.clone();
        }
    }
    json_response(StatusCode::OK, None, &document)
}

/// The `401` or `403` a request earns, or `None` when its token is good.
fn oauth_refusal(oauth: &OAuthMock, headers: &HeaderMap, body: &Bytes) -> Option<Response> {
    let authorization = header_str(headers, "authorization").map(str::to_owned);
    locked(&oauth.bearer_headers).push(authorization.clone());
    let metadata = format!(
        "resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
        base_url(headers)
    );
    let granted = authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|token| locked(&oauth.valid_tokens).get(token).cloned());
    let Some(granted) = granted else {
        let mut challenge = String::from("Bearer realm=\"mcp\"");
        if !oauth.hide_resource_metadata.load(Ordering::SeqCst) {
            challenge.push_str(&format!(", {metadata}"));
        }
        if let Some(scope) = &*locked(&oauth.challenge_scope) {
            challenge.push_str(&format!(", scope=\"{scope}\""));
        }
        return Some(json_response(
            StatusCode::UNAUTHORIZED,
            Some(("www-authenticate", challenge)),
            &json!({}),
        ));
    };
    let needed = locked(&oauth.tool_scope).clone()?;
    let is_tool_call = String::from_utf8_lossy(body).contains("\"tools/call\"");
    if is_tool_call && !granted.split(' ').any(|scope| scope == needed) {
        let challenge =
            format!("Bearer error=\"insufficient_scope\", scope=\"{needed}\", {metadata}");
        return Some(json_response(
            StatusCode::FORBIDDEN,
            Some(("www-authenticate", challenge)),
            &json!({}),
        ));
    }
    None
}

async fn resource_metadata(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    let Some(oauth) = &state.oauth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let base = base_url(&headers);
    let document = json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "scopes_supported": ["mcp:basic"],
    });
    with_overrides(document, &locked(&oauth.resource_metadata))
}

async fn server_metadata(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    let Some(oauth) = &state.oauth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let base = base_url(&headers);
    let document = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "authorization_response_iss_parameter_supported": true,
    });
    with_overrides(document, &locked(&oauth.server_metadata))
}

async fn register(State(state): State<Arc<ServerState>>, body: Bytes) -> Response {
    let oauth = state.oauth.as_ref().unwrap();
    let request: Value = serde_json::from_slice(&body).unwrap();
    let mut registrations = locked(&oauth.registrations);
    registrations.push(request);
    let client_id = format!("dcr-client-{}", registrations.len());
    json_response(StatusCode::CREATED, None, &json!({"client_id": client_id}))
}

/// Approves every request at once, as if the user had clicked "Allow".
async fn authorize(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let oauth = state.oauth.as_ref().unwrap();
    let code = format!("code-{}", oauth.counter.fetch_add(1, Ordering::SeqCst));
    let mut redirect = reqwest::Url::parse(&params["redirect_uri"]).unwrap();
    redirect
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &params["state"]);
    if !oauth.omit_response_issuer.load(Ordering::SeqCst) {
        let issuer = locked(&oauth.response_issuer)
            .clone()
            .unwrap_or_else(|| base_url(&headers));
        redirect.query_pairs_mut().append_pair("iss", &issuer);
    }
    locked(&oauth.authorize_requests).push(params.clone());
    locked(&oauth.codes).insert(code, params);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(redirect.as_str()).unwrap(),
    );
    (StatusCode::FOUND, headers).into_response()
}

async fn token(
    State(state): State<Arc<ServerState>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let oauth = state.oauth.as_ref().unwrap();
    locked(&oauth.token_requests).push(form.clone());
    let refuse =
        |error: &str| json_response(StatusCode::BAD_REQUEST, None, &json!({"error": error}));
    let scope = match form["grant_type"].as_str() {
        "authorization_code" => {
            let Some(request) = locked(&oauth.codes).remove(&form["code"]) else {
                return refuse("invalid_grant");
            };
            let challenge = {
                use base64::Engine as _;
                use sha2::Digest as _;
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(sha2::Sha256::digest(form["code_verifier"].as_bytes()))
            };
            let matches = request["code_challenge"] == challenge
                && request["code_challenge_method"] == "S256"
                && ["client_id", "redirect_uri", "resource"]
                    .iter()
                    .all(|key| request.get(*key) == form.get(*key));
            if !matches {
                return refuse("invalid_grant");
            }
            request.get("scope").cloned().unwrap_or_default()
        }
        _ => {
            if oauth.reject_refresh.load(Ordering::SeqCst) {
                return refuse("invalid_grant");
            }
            // Refresh tokens rotate, so each works exactly once.
            match locked(&oauth.refresh_tokens).remove(&form["refresh_token"]) {
                Some(scope) => scope,
                None => return refuse("invalid_grant"),
            }
        }
    };
    let n = oauth.counter.fetch_add(1, Ordering::SeqCst);
    let (access, refresh) = (format!("access-token-{n}"), format!("refresh-token-{n}"));
    locked(&oauth.valid_tokens).insert(access.clone(), scope.clone());
    locked(&oauth.refresh_tokens).insert(refresh.clone(), scope.clone());
    json_response(
        StatusCode::OK,
        None,
        &json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": oauth.expires_in.load(Ordering::SeqCst),
            "refresh_token": refresh,
            "scope": scope,
        }),
    )
}
