//! Streamable HTTP transport (MCP `2025-03-26`).
//!
//! Every client message is a separate `POST` to a single endpoint. Responses
//! are either a single JSON body or a `text/event-stream` carrying zero or
//! more server messages followed by the response to the request.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, redirect};
use serde_json::Value;
use shale_core::mcp::strip_redacted_query;
use shale_net::{
    DnsProxyGuard, PreflightError, ProxyCheck, SystemDnsResolver, SystemProxySnapshot,
    apply_os_proxy, apply_trust_roots, authority_has_at, has_control_chars, is_blocked_host,
    is_loopback_host, is_private_network_host, proxy_host,
};

use crate::error::{McpError, McpResult};
use crate::jsonrpc::{self, Incoming, RequestId};
use crate::transport::{MAX_MESSAGE_BYTES, Transport, TransportEventSender};

pub use shale_net::{DnsPolicy, ValidatingDnsResolver, is_blocked_ip};

const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const ERROR_BODY_SNIPPET: usize = 512;

/// Maximum number of server-initiated JSON-RPC requests answered per HTTP
/// response stream or batch to prevent reply amplification.
pub const MAX_SERVER_REQUESTS_PER_RESPONSE: usize = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_reserved_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "upgrade"
            | "cookie"
            | "content-type"
            | "accept"
            | SESSION_HEADER
            | PROTOCOL_HEADER
    )
}

/// Incremental parser for `text/event-stream` bodies.
///
/// Feeds raw chunks in and yields the `data` payload of each completed event.
/// Events without data (comments, priming events) are not dispatched.
#[derive(Debug)]
pub struct SseParser {
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    cap: usize,
}

impl SseParser {
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            has_data: false,
            cap,
        }
    }

    /// Consumes a chunk, returning the payloads of all events completed by it.
    pub fn push(&mut self, chunk: &[u8]) -> McpResult<Vec<Vec<u8>>> {
        let mut events = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                if let Some(event) = self.finish_line()? {
                    events.push(event);
                }
            } else {
                self.line.push(byte);
                if self.line.len() > self.cap {
                    return Err(McpError::ResponseTooLarge(self.cap));
                }
            }
        }
        Ok(events)
    }

    /// Flushes a trailing event when the stream ends without a blank line.
    pub fn finish(&mut self) -> McpResult<Option<Vec<u8>>> {
        if !self.line.is_empty() {
            let _ = self.finish_line()?;
        }
        Ok(self.dispatch())
    }

    fn dispatch(&mut self) -> Option<Vec<u8>> {
        let had = std::mem::take(&mut self.has_data);
        let data = std::mem::take(&mut self.data);
        (had && !data.is_empty()).then_some(data)
    }

    fn finish_line(&mut self) -> McpResult<Option<Vec<u8>>> {
        let mut line = std::mem::take(&mut self.line);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            return Ok(self.dispatch());
        }
        if line[0] == b':' {
            return Ok(None);
        }
        let (field, value) = match line.iter().position(|&b| b == b':') {
            Some(pos) => {
                let mut value = &line[pos + 1..];
                if value.first() == Some(&b' ') {
                    value = &value[1..];
                }
                (&line[..pos], value)
            }
            None => (&line[..], &[][..]),
        };
        if field == b"data" {
            let extra = value.len() + usize::from(self.has_data);
            if self.data.len() + extra > self.cap {
                return Err(McpError::ResponseTooLarge(self.cap));
            }
            if self.has_data {
                self.data.push(b'\n');
            }
            self.has_data = true;
            self.data.extend_from_slice(value);
        }
        Ok(None)
    }
}

#[derive(Default)]
struct SessionState {
    session_id: Option<String>,
    protocol_version: Option<String>,
}

#[derive(Default)]
struct ReplyBudget {
    sent: usize,
    aborted: bool,
}

/// JSON-RPC transport over MCP Streamable HTTP.
pub struct HttpTransport {
    client: Client,
    guard: DnsProxyGuard,
    url: Url,
    base_headers: HeaderMap,
    state: Mutex<SessionState>,
    events: TransportEventSender,
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut safe_url = self.url.clone();
        if safe_url.query().is_some() {
            safe_url.set_query(Some("[REDACTED]"));
        }
        let header_names: Vec<&str> = self.base_headers.keys().map(HeaderName::as_str).collect();
        let state = lock(&self.state);
        f.debug_struct("HttpTransport")
            .field("url", &safe_url.as_str())
            .field("header_names", &header_names)
            .field("has_session_id", &state.session_id.is_some())
            .field("protocol_version", &state.protocol_version)
            .finish()
    }
}

impl HttpTransport {
    /// Validates the endpoint and headers and builds the HTTP client.
    ///
    /// This reads the OS proxy settings and, the first time, the OS certificate
    /// store. Both can block, so call it from a blocking thread.
    pub fn new(
        raw_url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        events: TransportEventSender,
    ) -> McpResult<Self> {
        Self::build(
            raw_url,
            headers,
            events,
            Arc::new(SystemDnsResolver),
            None,
            false,
        )
    }

    /// Validates the endpoint and headers and builds the HTTP client with a
    /// custom inner DNS resolver wrapped in [`ValidatingDnsResolver`].
    ///
    /// Proxies are disabled so connect-time DNS validation always sees the
    /// target host, even when `HTTPS_PROXY` is set in the environment.
    pub fn new_with_resolver(
        raw_url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        events: TransportEventSender,
        resolver: Arc<dyn Resolve>,
    ) -> McpResult<Self> {
        Self::build(raw_url, headers, events, resolver, None, true)
    }

    /// Like [`Self::new_with_resolver`], but sends every request through
    /// `proxy` after validating the target hostname.
    ///
    /// `proxy` is not included in errors because it may embed credentials.
    ///
    /// # Errors
    /// Returns [`McpError::InvalidConfig`] when the endpoint or `proxy` is invalid.
    pub fn new_with_resolver_and_proxy(
        raw_url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        events: TransportEventSender,
        resolver: Arc<dyn Resolve>,
        proxy: &str,
    ) -> McpResult<Self> {
        Self::build(raw_url, headers, events, resolver, Some(proxy), false)
    }

    fn build(
        raw_url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        events: TransportEventSender,
        resolver: Arc<dyn Resolve>,
        explicit_proxy: Option<&str>,
        hermetic_direct: bool,
    ) -> McpResult<Self> {
        if has_control_chars(raw_url) {
            return Err(McpError::InvalidConfig(
                "server URL must not contain control characters".into(),
            ));
        }
        let trimmed = raw_url.trim();
        // A saved query that could not be read arrives as a redaction marker.
        let trimmed = strip_redacted_query(trimmed).unwrap_or(trimmed);
        let url = Url::parse(trimmed)
            .map_err(|_| McpError::InvalidConfig("server URL is not a valid URL".into()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(McpError::InvalidConfig(
                "server URL must use http:// or https://".into(),
            ));
        }
        if !url.username().is_empty() || url.password().is_some() || authority_has_at(trimmed) {
            return Err(McpError::InvalidConfig(
                "server URL must not embed credentials; use an Authorization header".into(),
            ));
        }
        if url.host().is_none() {
            return Err(McpError::InvalidConfig("server URL has no host".into()));
        }
        if is_blocked_host(&url) {
            return Err(McpError::InvalidConfig(
                "server URL points to a blocked link-local, unspecified, or metadata address"
                    .into(),
            ));
        }
        let is_loopback = is_loopback_host(&url);
        if url.scheme() == "http" && !is_loopback {
            return Err(McpError::InvalidConfig(
                "plain http:// is only allowed for loopback endpoints; use https://".into(),
            ));
        }
        let mut base_headers = HeaderMap::new();
        for (name, value) in headers {
            if name.is_empty() || has_control_chars(name) {
                return Err(McpError::InvalidConfig(
                    "header name must not be empty or contain control characters".into(),
                ));
            }
            if has_control_chars(value) {
                return Err(McpError::InvalidConfig(format!(
                    "header `{name}` value must not contain control characters"
                )));
            }
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| McpError::InvalidConfig(format!("invalid header name `{name}`")))?;
            if is_reserved_header(&name) {
                return Err(McpError::InvalidConfig(format!(
                    "header `{name}` is reserved and cannot be overridden"
                )));
            }
            let mut value = HeaderValue::from_str(value).map_err(|_| {
                McpError::InvalidConfig(format!("invalid value for header `{name}`"))
            })?;
            value.set_sensitive(true);
            base_headers.insert(name, value);
        }
        // Plain `http://` was limited to loopback hosts above, so it always gets
        // the loopback-only policy. Any other host may resolve to a LAN or public
        // address but not to loopback, which would let a remote name rebind to a
        // service on this machine.
        let dns_policy = if is_loopback {
            DnsPolicy::LoopbackOnly
        } else {
            DnsPolicy::PrivateOrPublic
        };
        let mut builder = Client::builder()
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("shale-mcp/", env!("CARGO_PKG_VERSION")));
        // Plain `http://` never does a TLS handshake: redirects are off.
        if url.scheme() == "https" {
            builder = apply_trust_roots(builder);
        }
        let check = if let Some(raw_proxy) = explicit_proxy {
            let proxy = reqwest::Proxy::all(raw_proxy)
                .map_err(|_| McpError::InvalidConfig("proxy URL is not valid".to_owned()))?;
            builder = builder.proxy(proxy);
            ProxyCheck::Always {
                proxy_host: proxy_host(raw_proxy),
            }
        } else if is_loopback || is_private_network_host(&url) || hermetic_direct {
            // As for providers, servers on the user's own network are dialed
            // directly. A proxy usually cannot reach them.
            builder = builder.no_proxy();
            ProxyCheck::Never
        } else {
            let snapshot = SystemProxySnapshot::from_env();
            builder = apply_os_proxy(builder, &snapshot);
            ProxyCheck::System(snapshot)
        };
        // The policy above is for the server. When a proxy is used, only its own
        // hostname may also resolve to an address the policy refuses.
        let guard = DnsProxyGuard::new(resolver, dns_policy, check);
        let client = builder.dns_resolver(guard.resolver_for(&url)).build()?;
        Ok(Self {
            client,
            guard,
            url,
            base_headers,
            state: Mutex::new(SessionState::default()),
            events,
        })
    }

    async fn ensure_target_resolved(&self, timeout: Duration) -> McpResult<()> {
        match self.guard.preflight(&self.url, timeout).await {
            Ok(()) => Ok(()),
            Err(PreflightError::TimedOut { .. }) => Err(McpError::Timeout(timeout)),
            Err(err) => Err(McpError::Http(err.to_string())),
        }
    }

    /// Current `Mcp-Session-Id`, if the server issued one.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        lock(&self.state).session_id.clone()
    }

    fn scrub_secrets(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for value in self.base_headers.values() {
            if let Ok(raw) = value.to_str() {
                let raw = raw.trim();
                if raw.len() >= 4 {
                    out = out.replace(raw, "[REDACTED]");
                }
                if let Some(token) = raw
                    .strip_prefix("Bearer ")
                    .or_else(|| raw.strip_prefix("bearer "))
                {
                    let token = token.trim();
                    if token.len() >= 4 {
                        out = out.replace(token, "[REDACTED]");
                    }
                }
            }
        }
        out
    }

    fn decorate(&self, builder: RequestBuilder, with_session: bool) -> RequestBuilder {
        let mut headers = self.base_headers.clone();
        if with_session {
            let state = lock(&self.state);
            if let Some(id) = &state.session_id
                && let Ok(mut value) = HeaderValue::from_str(id)
            {
                value.set_sensitive(true);
                headers.insert(HeaderName::from_static(SESSION_HEADER), value);
            }
            if let Some(version) = &state.protocol_version
                && let Ok(value) = HeaderValue::from_str(version)
            {
                headers.insert(HeaderName::from_static(PROTOCOL_HEADER), value);
            }
        }
        builder.headers(headers)
    }

    fn post_builder(
        &self,
        body: String,
        with_session: bool,
        timeout: Option<Duration>,
    ) -> RequestBuilder {
        let mut builder = self.client.post(self.url.clone());
        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }
        self.decorate(builder, with_session)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(body)
    }

    /// Sends a POST and maps non-success statuses to errors.
    async fn post(
        &self,
        body: String,
        with_session: bool,
        timeout: Option<Duration>,
    ) -> McpResult<Response> {
        self.ensure_target_resolved(timeout.unwrap_or(CONNECT_TIMEOUT))
            .await?;
        let had_session = with_session && lock(&self.state).session_id.is_some();
        let response = self
            .post_builder(body, with_session, timeout)
            .send()
            .await
            .map_err(|err| {
                if let Some(limit) = timeout
                    && err.is_timeout()
                {
                    McpError::Timeout(limit)
                } else {
                    McpError::from(err)
                }
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        match status {
            StatusCode::NOT_FOUND if had_session => Err(McpError::SessionExpired),
            StatusCode::UNAUTHORIZED => Err(McpError::Unauthorized),
            _ => {
                let snippet = self.scrub_secrets(&read_snippet(response).await);
                Err(McpError::HttpStatus {
                    status: status.as_u16(),
                    body: snippet,
                })
            }
        }
    }

    /// Answers a server-initiated JSON-RPC request with a bounded timeout.
    /// Returns `false` if the reply timed out so callers can stop compounding stalls.
    async fn reply_to_server_request(&self, id: &RequestId, method: &str) -> bool {
        let reply = jsonrpc::reply_to_server_request(id, method);
        let Ok(body) = serde_json::to_string(&reply) else {
            return true;
        };
        match tokio::time::timeout(
            SERVER_REPLY_TIMEOUT,
            self.post(body, true, Some(SERVER_REPLY_TIMEOUT)),
        )
        .await
        {
            Ok(Ok(_)) => true,
            Ok(Err(McpError::Timeout(_))) | Err(_) => {
                tracing::warn!(
                    method = %method,
                    timeout = ?SERVER_REPLY_TIMEOUT,
                    "timed out answering server-initiated request over http"
                );
                false
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "failed to answer server request over http");
                true
            }
        }
    }

    /// Handles one decoded message. Returns the outcome if it answers `id`.
    async fn handle_incoming(
        &self,
        message: Incoming,
        id: u64,
        budget: &mut ReplyBudget,
    ) -> Option<McpResult<Value>> {
        match message {
            Incoming::Response {
                id: resp_id,
                outcome,
            } => {
                if resp_id.as_ref().and_then(RequestId::as_client_id) == Some(id) {
                    Some(outcome.map_err(|e| McpError::Rpc {
                        code: e.code,
                        message: e.message,
                    }))
                } else {
                    tracing::debug!("ignoring http response with unmatched id");
                    None
                }
            }
            Incoming::Request {
                id: server_id,
                method,
                ..
            } => {
                if budget.aborted || budget.sent >= MAX_SERVER_REQUESTS_PER_RESPONSE {
                    if !budget.aborted {
                        tracing::warn!(
                            limit = MAX_SERVER_REQUESTS_PER_RESPONSE,
                            "ignoring excess server-initiated requests in http response"
                        );
                        budget.aborted = true;
                    }
                    return None;
                }
                budget.sent += 1;
                if !self.reply_to_server_request(&server_id, &method).await {
                    budget.aborted = true;
                }
                None
            }
            Incoming::Notification { method, params } => {
                self.events.send_notification(method, params);
                None
            }
        }
    }

    async fn handle_payload(
        &self,
        payload: &[u8],
        id: u64,
        budget: &mut ReplyBudget,
    ) -> Option<McpResult<Value>> {
        let messages = match jsonrpc::parse_payload(payload) {
            Ok(messages) => messages,
            Err(err) => {
                tracing::debug!(error = %err, "skipping undecodable http payload");
                return None;
            }
        };
        let mut found = None;
        for message in messages {
            if let Some(outcome) = self.handle_incoming(message, id, budget).await {
                found = Some(outcome);
            }
        }
        found
    }

    async fn read_json_response(&self, response: Response, id: u64) -> McpResult<Value> {
        if response
            .content_length()
            .is_some_and(|len| len > MAX_MESSAGE_BYTES as u64)
        {
            return Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES));
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() + chunk.len() > MAX_MESSAGE_BYTES {
                return Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES));
            }
            body.extend_from_slice(&chunk);
        }
        let mut budget = ReplyBudget::default();
        self.handle_payload(&body, id, &mut budget)
            .await
            .unwrap_or_else(|| {
                Err(McpError::Protocol(
                    "response did not contain a reply".into(),
                ))
            })
    }

    async fn read_sse_response(&self, response: Response, id: u64) -> McpResult<Value> {
        let mut parser = SseParser::new(MAX_MESSAGE_BYTES);
        let mut stream = response.bytes_stream();
        let mut budget = ReplyBudget::default();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            for event in parser.push(&chunk)? {
                if let Some(outcome) = self.handle_payload(&event, id, &mut budget).await {
                    return outcome;
                }
            }
        }
        if let Some(event) = parser.finish()?
            && let Some(outcome) = self.handle_payload(&event, id, &mut budget).await
        {
            return outcome;
        }
        Err(McpError::Protocol(
            "event stream ended before the response arrived".into(),
        ))
    }
}

async fn read_snippet(response: Response) -> String {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        body.extend_from_slice(&chunk);
        if body.len() >= ERROR_BODY_SNIPPET {
            break;
        }
    }
    body.truncate(ERROR_BODY_SNIPPET);
    String::from_utf8_lossy(&body).trim().to_owned()
}

#[async_trait]
impl Transport for HttpTransport {
    async fn request(&self, id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        let is_initialize = method == "initialize";
        if is_initialize {
            // A fresh handshake always starts a fresh session.
            *lock(&self.state) = SessionState::default();
        }
        let body = serde_json::to_string(&jsonrpc::request(id, method, params))?;
        let response = self.post(body, !is_initialize, None).await?;
        if is_initialize
            && let Some(session) = response
                .headers()
                .get(SESSION_HEADER)
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty() && v.bytes().all(|b| (0x21..=0x7e).contains(&b)))
        {
            lock(&self.state).session_id = Some(session.to_owned());
        }
        if response.status() == StatusCode::ACCEPTED {
            return Err(McpError::Protocol(
                "server accepted a request without answering it".into(),
            ));
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.starts_with("application/json") {
            self.read_json_response(response, id).await
        } else if content_type.starts_with("text/event-stream") {
            self.read_sse_response(response, id).await
        } else {
            Err(McpError::Protocol(format!(
                "unexpected response content type `{content_type}`"
            )))
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> McpResult<()> {
        let body = serde_json::to_string(&jsonrpc::notification(method, params))?;
        tokio::time::timeout(NOTIFY_TIMEOUT, self.post(body, true, Some(NOTIFY_TIMEOUT)))
            .await
            .map_err(|_| McpError::Timeout(NOTIFY_TIMEOUT))?
            .map(|_| ())
    }

    fn set_protocol_version(&self, version: &str) {
        lock(&self.state).protocol_version = Some(version.to_owned());
    }

    async fn shutdown(&self) {
        let session = lock(&self.state).session_id.take();
        if session.is_none() {
            return;
        }
        if let Err(err) = self.ensure_target_resolved(DELETE_TIMEOUT).await {
            tracing::debug!(error = %err, "mcp session DELETE blocked by DNS policy");
            self.events.send_closed("disconnected".into());
            return;
        }
        // Restore the session id just for the DELETE request.
        let builder = self.client.delete(self.url.clone()).timeout(DELETE_TIMEOUT);
        let mut headers = self.base_headers.clone();
        if let Some(id) = session
            && let Ok(mut value) = HeaderValue::from_str(&id)
        {
            value.set_sensitive(true);
            headers.insert(HeaderName::from_static(SESSION_HEADER), value);
        }
        if let Some(version) = lock(&self.state).protocol_version.clone()
            && let Ok(value) = HeaderValue::from_str(&version)
        {
            headers.insert(HeaderName::from_static(PROTOCOL_HEADER), value);
        }
        // Servers may answer 405 when clients cannot terminate sessions.
        if let Err(err) = builder.headers(headers).send().await {
            tracing::debug!(error = %err.without_url(), "mcp session DELETE failed");
        }
        self.events.send_closed("disconnected".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{TRANSPORT_EVENT_QUEUE_CAP, transport_event_channel};
    use std::collections::BTreeMap;

    fn events(parser: &mut SseParser, chunks: &[&[u8]]) -> Vec<String> {
        let mut out = Vec::new();
        for chunk in chunks {
            for event in parser.push(chunk).unwrap() {
                out.push(String::from_utf8(event).unwrap());
            }
        }
        if let Some(event) = parser.finish().unwrap() {
            out.push(String::from_utf8(event).unwrap());
        }
        out
    }

    #[test]
    fn sse_parses_split_chunks_crlf_and_multiline_data() {
        let mut p = SseParser::new(1024);
        let out = events(
            &mut p,
            &[
                b": comment\r\nevent: message\r\ndata: {\"a\"",
                b":1}\r\n\r\ndata: l1\ndata: l2\n\nid: 3\n\ndata:nospace\n",
            ],
        );
        assert_eq!(out, vec![r#"{"a":1}"#, "l1\nl2", "nospace"]);
    }

    #[test]
    fn sse_enforces_cap() {
        let mut p = SseParser::new(8);
        assert!(p.push(b"data: 0123456789").is_err());

        let mut p2 = SseParser::new(10);
        assert!(p2.push(b"data: 1234\n").is_ok());
        assert!(p2.push(b"data: 1234\n").is_ok());
        assert!(p2.push(b"data: 1234\n").is_err());
    }

    #[test]
    fn rejects_bad_urls_and_headers() {
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let none = BTreeMap::new();
        for url in [
            "file:///etc/passwd",
            "ftp://example.com",
            "not a url",
            "http://",
        ] {
            assert!(
                matches!(
                    HttpTransport::new(url, &none, tx.clone()),
                    Err(McpError::InvalidConfig(_))
                ),
                "{url}"
            );
        }
        let bad = BTreeMap::from([("bad header".to_owned(), "v".to_owned())]);
        assert!(HttpTransport::new("https://example.com/mcp", &bad, tx.clone()).is_err());
        let ok = BTreeMap::from([("Authorization".to_owned(), "Bearer t".to_owned())]);
        let transport = HttpTransport::new("https://example.com/mcp", &ok, tx).unwrap();
        assert!(transport.base_headers["authorization"].is_sensitive());
    }

    #[test]
    fn servers_on_the_users_own_network_are_dialed_without_a_proxy() {
        // Stands in for the OS settings. If a proxy variable is set where this
        // runs, it applies instead, and the same rule holds.
        shale_net::install_os_proxy_reader(|| {
            shale_net::OsProxySettings::new(None, Some("127.0.0.1:9"), [""; 0], false)
        });
        let none = std::collections::BTreeMap::new();
        for (url, proxied) in [
            ("https://192.168.1.20/mcp", false),
            ("https://[fd12::1]/mcp", false),
            ("https://nas.local/mcp", false),
            ("https://box.lan/mcp", false),
            ("https://intranet/mcp", false),
            ("https://localhost/mcp", false),
            ("http://127.0.0.1:3000/mcp", false),
            ("https://mcp.example.com/mcp", true),
        ] {
            let (events, _events_rx) = crate::transport::transport_event_channel(1);
            let transport = HttpTransport::new(url, &none, events).expect(url);
            assert_eq!(transport.guard.is_proxied(&transport.url), proxied, "{url}");
        }
    }
}
