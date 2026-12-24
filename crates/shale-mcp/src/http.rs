//! Streamable HTTP transport (MCP `2025-03-26` through `2026-07-28`).
//!
//! A request that declares a protocol version in `_meta` is sent under the
//! modern (`2026-07-28`) rules: no session, and headers that mirror the body.
//! Every other message follows the session-based legacy rules.
//!
//! Every client message is a separate `POST` to a single endpoint. Responses
//! are either a single JSON body or a `text/event-stream` carrying zero or
//! more server messages followed by the response to the request. In legacy
//! sessions such a stream can be resumed, and a standalone `GET` stream carries
//! messages that belong to no request. Both are implemented in `http_stream`.

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, redirect};
use serde_json::Value;
use shale_core::mcp::strip_redacted_query;
use tokio::sync::{oneshot, watch};

use crate::error::{McpError, McpResult};
use crate::http_stream::ServerStreamSlot;
use crate::jsonrpc::{self, Incoming, RequestId};
use crate::mirror::{self, ToolHeaderBindings};
use crate::protocol::{declared_version, is_modern_version};
use crate::proxy_dns::{DnsProxyGuard, PreflightError, ProxyCheck, SystemProxySnapshot};
use crate::transport::{MAX_MESSAGE_BYTES, Transport, TransportBinding, TransportEventSender};

const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";
pub(crate) const LAST_EVENT_ID_HEADER: &str = "last-event-id";
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an abandoned `initialize` is awaited to end the session it opens.
const ABANDONED_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const ERROR_BODY_SNIPPET: usize = 512;
/// Maximum size of an error body read in search of a JSON-RPC error.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Maximum number of server-initiated JSON-RPC requests answered per HTTP
/// response stream or batch to prevent reply amplification.
pub const MAX_SERVER_REQUESTS_PER_RESPONSE: usize = 8;

/// Maximum number of elicitations accepted per HTTP response stream. Higher
/// than [`MAX_SERVER_REQUESTS_PER_RESPONSE`] because a tool may walk the user
/// through several steps and the client rate limits prompts itself.
const MAX_ELICITATIONS_PER_RESPONSE: usize = 64;
/// How often the reply allowance is renewed on the long-lived server stream,
/// where regular keep-alive `ping`s must keep being answered.
const REPLY_BUDGET_WINDOW: Duration = Duration::from_secs(10);

/// Longest SSE event id kept for `Last-Event-ID`.
const MAX_EVENT_ID_BYTES: usize = 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn authority_has_at(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.contains('@')
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub(crate) fn is_loopback_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return is_loopback_ip(ip);
    }
    let norm = host.trim_end_matches('.').to_ascii_lowercase();
    norm == "localhost" || norm.ends_with(".localhost")
}

/// Returns `true` if `ip` belongs to a blocked metadata, link-local,
/// unspecified, shared/CGNAT, multicast, reserved, or IPv6 transition range.
#[must_use]
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            // 0.0.0.0/8 ("this network"), 169.254.0.0/16 (link-local / IMDS),
            // 100.64.0.0/10 (RFC 6598 CGNAT / Alibaba Cloud IMDS),
            // 224.0.0.0/4 (multicast), 240.0.0.0/4 (reserved + broadcast).
            octets[0] == 0
                || v4.is_link_local()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || v4.is_broadcast()
                || v4.is_multicast()
                || octets[0] >= 240
        }
        IpAddr::V6(v6) => {
            // Explicitly allow IPv6 loopback (`::1`) before inspecting
            // `to_ipv4()`, which maps `::1` to `0.0.0.1`.
            if v6.is_loopback() {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`, including `::`).
            if v6.to_ipv4().is_some() {
                return true;
            }
            let segs = v6.segments();
            // Unspecified (`::`), link-local (`fe80::/10`), multicast (`ff00::/8`),
            // AWS EC2 IPv6 IMDS/DNS (`fd00:ec2::/32`),
            // NAT64 (`64:ff9b::/96` and `64:ff9b:1::/48`),
            // 6to4 (`2002::/16`), Teredo (`2001:0000::/32`).
            v6.is_unspecified()
                || (segs[0] & 0xffc0) == 0xfe80
                || v6.is_multicast()
                || (segs[0] == 0xfd00 && segs[1] == 0x0ec2)
                || (segs[0] == 0x0064
                    && segs[1] == 0xff9b
                    && segs[2] == 0
                    && segs[3] == 0
                    && segs[4] == 0
                    && segs[5] == 0)
                || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
                || segs[0] == 0x2002
                || (segs[0] == 0x2001 && segs[1] == 0x0000)
        }
    }
}

fn is_blocked_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return is_blocked_ip(ip);
    }
    let norm = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "metadata.google.internal"
            | "metadata.goog"
            | "metadata.aws.internal"
            | "instance-data"
            | "169.254.169.254"
    )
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
            | LAST_EVENT_ID_HEADER
    ) || mirror::is_mirrored_header(name.as_str())
}

/// Default system DNS resolver backed by `tokio::net::lookup_host`.
struct SystemDnsResolver;

impl Resolve for SystemDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Connect-time DNS resolver that validates every resolved IP address before
/// handing the pinned `SocketAddr`s to `reqwest`, preventing DNS-based SSRF
/// and DNS rebinding.
pub struct ValidatingDnsResolver {
    inner: Arc<dyn Resolve>,
    loopback_only: bool,
}

impl ValidatingDnsResolver {
    /// Creates a validating resolver backed by the OS DNS resolver.
    #[must_use]
    pub fn new(loopback_only: bool) -> Self {
        Self {
            inner: Arc::new(SystemDnsResolver),
            loopback_only,
        }
    }

    /// Wraps a custom [`Resolve`] implementation (useful for testing).
    #[must_use]
    pub fn with_resolver(inner: Arc<dyn Resolve>, loopback_only: bool) -> Self {
        Self {
            inner,
            loopback_only,
        }
    }
}

impl Resolve for ValidatingDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let inner = Arc::clone(&self.inner);
        let loopback_only = self.loopback_only;
        Box::pin(async move {
            let resolved = inner.resolve(name).await?;
            let addrs: Vec<SocketAddr> = resolved.collect();
            if addrs.is_empty() {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "DNS resolution returned no addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                let ip = addr.ip();
                if is_blocked_ip(ip) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("resolved IP `{ip}` is blocked by SSRF policy"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                if loopback_only && !is_loopback_ip(ip) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("plaintext http:// endpoint resolved to non-loopback IP `{ip}`"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Incremental parser for `text/event-stream` bodies.
///
/// Feeds raw chunks in and yields the `data` payload of each completed event.
/// Events without data (comments, priming events) are not dispatched, but
/// their `id` and `retry` fields still update the resume state.
#[derive(Debug)]
pub struct SseParser {
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    /// Latest `id` field. It becomes `last_event_id` once its event is
    /// complete, so an event cut off mid-way is replayed on resume.
    pending_event_id: Vec<u8>,
    last_event_id: Vec<u8>,
    retry: Option<Duration>,
    cap: usize,
}

impl SseParser {
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            has_data: false,
            pending_event_id: Vec::new(),
            last_event_id: Vec::new(),
            retry: None,
            cap,
        }
    }

    /// Id of the last complete event, or empty when there is none.
    #[must_use]
    pub fn last_event_id(&self) -> &[u8] {
        &self.last_event_id
    }

    /// Reconnect delay requested by the server through `retry`.
    #[must_use]
    pub fn retry(&self) -> Option<Duration> {
        self.retry
    }

    /// `Last-Event-ID` value to resume with, if the server sent a usable id.
    pub(crate) fn last_event_id_header(&self) -> Option<HeaderValue> {
        if self.last_event_id.is_empty() {
            return None;
        }
        HeaderValue::from_bytes(&self.last_event_id).ok()
    }

    /// Discards a partial event but keeps the resume state.
    pub(crate) fn start_new_connection(&mut self) {
        self.line.clear();
        self.data.clear();
        self.has_data = false;
        self.pending_event_id.clone_from(&self.last_event_id);
    }

    /// Drops the resume point so the next connection starts a fresh stream.
    pub(crate) fn forget_event_id(&mut self) {
        self.last_event_id.clear();
        self.pending_event_id.clear();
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
            self.last_event_id.clone_from(&self.pending_event_id);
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
        } else if field == b"id" {
            // The SSE specification ignores ids that contain NUL.
            if !value.contains(&0) {
                self.pending_event_id.clear();
                if value.len() <= MAX_EVENT_ID_BYTES {
                    self.pending_event_id.extend_from_slice(value);
                }
            }
        } else if field == b"retry"
            && value.iter().all(u8::is_ascii_digit)
            && let Some(millis) = std::str::from_utf8(value)
                .ok()
                .and_then(|digits| digits.parse().ok())
        {
            self.retry = Some(Duration::from_millis(millis));
        }
        Ok(None)
    }
}

#[derive(Default)]
struct SessionState {
    session_id: Option<String>,
    protocol_version: Option<String>,
    /// The server answered `initialize`, but `notifications/initialized` has
    /// not been delivered yet. It stays set if the handshake fails or is
    /// abandoned in between, so that such a session is never used.
    handshake_incomplete: bool,
}

/// First protocol revision without sessions, `GET` streams and `Last-Event-ID`.
/// Revisions are dates, so they compare as strings.
const FIRST_STATELESS_REVISION: &str = "2026-07-28";

/// Limits how many server-initiated requests are answered.
#[derive(Default)]
pub(crate) struct ReplyBudget {
    sent: usize,
    /// Requests handed to the client, which answers them on its own time.
    handed_over: usize,
    aborted: bool,
    /// When the current allowance started, for budgets that renew.
    window_started: Option<Instant>,
}

impl ReplyBudget {
    /// A budget that is granted again every [`REPLY_BUDGET_WINDOW`].
    pub(crate) fn renewing() -> Self {
        Self {
            window_started: Some(Instant::now()),
            ..Self::default()
        }
    }

    fn renew_if_due(&mut self) {
        if self
            .window_started
            .is_some_and(|started| started.elapsed() >= REPLY_BUDGET_WINDOW)
        {
            *self = Self::renewing();
        }
    }
}

/// JSON-RPC transport over MCP Streamable HTTP.
pub struct HttpTransport {
    pub(crate) client: Client,
    guard: DnsProxyGuard,
    pub(crate) url: Url,
    base_headers: HeaderMap,
    state: Mutex<SessionState>,
    tool_headers: Mutex<ToolHeaderBindings>,
    pub(crate) events: TransportEventSender,
    server_stream: Mutex<ServerStreamSlot>,
    /// Turns `true` once, on shutdown. Everything that reconnects stops then.
    pub(crate) closed: watch::Sender<bool>,
}

/// Which protocol rules a single POST follows.
pub(crate) enum PostEra {
    /// `initialize`: starts a session, so it carries none.
    LegacyHandshake,
    /// Carries the session id and negotiated version, if any.
    Legacy,
    /// Stateless; carries these headers derived from the body.
    Modern(HeaderMap),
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
        let loopback_only = url.scheme() == "http";
        let validating = Arc::new(ValidatingDnsResolver::with_resolver(
            resolver,
            loopback_only,
        ));
        let mut builder = Client::builder()
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .dns_resolver(Arc::clone(&validating))
            .user_agent(concat!("shale-mcp/", env!("CARGO_PKG_VERSION")));
        let check = if let Some(raw_proxy) = explicit_proxy {
            let proxy = reqwest::Proxy::all(raw_proxy)
                .map_err(|_| McpError::InvalidConfig("proxy URL is not valid".to_owned()))?;
            builder = builder.proxy(proxy);
            ProxyCheck::Always
        } else if is_loopback || hermetic_direct {
            builder = builder.no_proxy();
            ProxyCheck::Never
        } else {
            ProxyCheck::System(SystemProxySnapshot::from_env())
        };
        let client = builder.build()?;
        Ok(Self {
            client,
            guard: DnsProxyGuard::new(validating, check),
            url,
            base_headers,
            state: Mutex::new(SessionState::default()),
            tool_headers: Mutex::new(ToolHeaderBindings::new()),
            events,
            server_stream: Mutex::new(ServerStreamSlot::default()),
            closed: watch::Sender::new(false),
        })
    }

    pub(crate) fn server_stream_slot(&self) -> MutexGuard<'_, ServerStreamSlot> {
        lock(&self.server_stream)
    }

    pub(crate) async fn ensure_target_resolved(&self, timeout: Duration) -> McpResult<()> {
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

    /// Whether this connection follows the legacy, session-based revisions.
    ///
    /// The one check that decides whether event streams are resumed with `GET`
    /// and whether the standalone server stream exists. It is also `true` before
    /// a version is negotiated. A request that declares a modern version, such
    /// as the version probe sent then, is never resumed (see [`PostEra`]).
    pub(crate) fn has_legacy_session(&self) -> bool {
        lock(&self.state)
            .protocol_version
            .as_deref()
            .is_none_or(|version| version < FIRST_STATELESS_REVISION)
    }

    pub(crate) fn handshake_incomplete(&self) -> bool {
        lock(&self.state).handshake_incomplete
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

    pub(crate) fn decorate(&self, builder: RequestBuilder, era: &PostEra) -> RequestBuilder {
        let mut headers = self.base_headers.clone();
        if let PostEra::Modern(mirrored) = era {
            headers.extend(mirrored.clone());
        }
        if matches!(era, PostEra::Legacy) {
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
        era: &PostEra,
        timeout: Option<Duration>,
    ) -> RequestBuilder {
        let mut builder = self.client.post(self.url.clone());
        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }
        self.decorate(builder, era)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(body)
    }

    /// Sends a POST and maps non-success statuses to errors.
    async fn post(
        &self,
        body: String,
        era: PostEra,
        timeout: Option<Duration>,
    ) -> McpResult<Response> {
        self.ensure_target_resolved(timeout.unwrap_or(CONNECT_TIMEOUT))
            .await?;
        let had_session = matches!(era, PostEra::Legacy) && lock(&self.state).session_id.is_some();
        let response = self
            .post_builder(body, &era, timeout)
            .send()
            .await
            .map_err(|err| post_error(err, timeout))?;
        self.require_success(response, &era, had_session).await
    }

    /// Sends `initialize` so that a session it opens is always either used or
    /// ended, even if the caller gives up or the server is turned off first.
    async fn post_initialize(&self, body: String) -> McpResult<OpenedSession> {
        self.ensure_target_resolved(CONNECT_TIMEOUT).await?;
        let request = self.post_builder(body, &PostEra::LegacyHandshake, None);
        let terminator = self.session_terminator();
        let (mut result_tx, result_rx) = oneshot::channel();
        tokio::spawn(async move {
            let send = request.send();
            tokio::pin!(send);
            let sent = tokio::select! {
                sent = &mut send => sent,
                () = result_tx.closed() => {
                    match tokio::time::timeout(ABANDONED_INITIALIZE_TIMEOUT, send).await {
                        Ok(sent) => sent,
                        Err(_) => return,
                    }
                }
            };
            // Without a receiver the value is dropped, which ends the session.
            let _ = result_tx.send(sent.map(|response| OpenedSession::new(response, &terminator)));
        });
        result_rx
            .await
            .map_err(|_| McpError::ResponseLost("the request was abandoned".into()))?
            .map_err(|err| post_error(err, None))
    }

    fn session_terminator(&self) -> SessionTerminator {
        SessionTerminator {
            client: self.client.clone(),
            url: self.url.clone(),
            headers: self.base_headers.clone(),
        }
    }

    /// Maps non-success statuses to errors.
    async fn require_success(
        &self,
        response: Response,
        era: &PostEra,
        had_session: bool,
    ) -> McpResult<Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        match status {
            StatusCode::NOT_FOUND if had_session => Err(McpError::SessionExpired),
            StatusCode::UNAUTHORIZED => Err(McpError::Unauthorized),
            _ => {
                let body = read_error_body(response).await;
                if status.is_client_error()
                    && let Some(err) = self.rpc_error_from_body(&body, era)
                {
                    return Err(err);
                }
                let snippet = &body[..body.len().min(ERROR_BODY_SNIPPET)];
                Err(McpError::HttpStatus {
                    status: status.as_u16(),
                    body: self.scrub_secrets(String::from_utf8_lossy(snippet).trim()),
                })
            }
        }
    }

    /// Extracts the JSON-RPC error a modern server puts in a `4xx` body.
    ///
    /// Legacy requests keep the plain HTTP status unless the error is about the
    /// protocol version: the server refuses the one in `initialize`, or no
    /// longer speaks the negotiated one.
    fn rpc_error_from_body(&self, body: &[u8], era: &PostEra) -> Option<McpError> {
        let Incoming::Response {
            outcome: Err(mut error),
            ..
        } = jsonrpc::parse_payload(body).ok()?.pop()?
        else {
            return None;
        };
        error.message = self.scrub_secrets(&error.message);
        let error = McpError::from(error);
        let keep = match era {
            PostEra::Modern(_) => true,
            PostEra::LegacyHandshake => is_version_refusal(&error),
            PostEra::Legacy => matches!(error, McpError::VersionRejected { .. }),
        };
        keep.then_some(error)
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
            self.post(body, PostEra::Legacy, Some(SERVER_REPLY_TIMEOUT)),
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
                // Only the kind: the body may repeat what the user entered in a form.
                let error = err.kind_for_log();
                tracing::debug!(%error, "failed to answer server request over http");
                true
            }
        }
    }

    /// Handles one decoded message. Returns the outcome if it answers `id`,
    /// which is `None` on streams that carry no replies.
    async fn handle_incoming(
        &self,
        message: Incoming,
        id: Option<u64>,
        budget: &mut ReplyBudget,
    ) -> Option<McpResult<Value>> {
        match message {
            Incoming::Response {
                id: resp_id,
                outcome,
            } => {
                if id.is_some() && resp_id.as_ref().and_then(RequestId::as_client_id) == id {
                    Some(outcome.map_err(McpError::from))
                } else if id.is_some()
                    && resp_id.is_none()
                    && let Err(refusal) = outcome.map_err(McpError::from)
                    && is_version_refusal(&refusal)
                {
                    // Some servers refuse a version before they read the id.
                    // The body answers this POST, so the error does as well.
                    Some(Err(refusal))
                } else {
                    tracing::debug!("ignoring http response with unmatched id");
                    None
                }
            }
            Incoming::Request {
                id: server_id,
                method,
                params,
            } => {
                if !self.has_legacy_session() {
                    // Modern servers must not send requests, and modern
                    // clients must not post responses.
                    tracing::debug!(method = %method, "ignoring request from modern mcp server");
                    return None;
                }
                budget.renew_if_due();
                // Without an `id` this is the server stream, which does not say
                // which call the request belongs to.
                if budget.handed_over < MAX_ELICITATIONS_PER_RESPONSE
                    && self
                        .events
                        .try_send_request(&server_id, &method, params, id)
                {
                    budget.handed_over += 1;
                    return None;
                }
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

    pub(crate) async fn handle_payload(
        &self,
        payload: &[u8],
        id: Option<u64>,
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
            let chunk =
                chunk.map_err(|err| McpError::ResponseLost(McpError::from(err).to_string()))?;
            if body.len() + chunk.len() > MAX_MESSAGE_BYTES {
                return Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES));
            }
            body.extend_from_slice(&chunk);
        }
        let mut budget = ReplyBudget::default();
        self.handle_payload(&body, Some(id), &mut budget)
            .await
            .unwrap_or_else(|| {
                Err(McpError::Protocol(
                    "response did not contain a reply".into(),
                ))
            })
    }
}

/// Whether the server did not accept the protocol version of a request.
fn is_version_refusal(err: &McpError) -> bool {
    matches!(
        err,
        McpError::VersionRejected { .. } | McpError::InitializeVersionRefused { .. }
    )
}

/// Classifies a `POST` that got no answer.
fn post_error(err: reqwest::Error, timeout: Option<Duration>) -> McpError {
    if let Some(limit) = timeout
        && err.is_timeout()
    {
        McpError::Timeout(limit)
    } else if err.is_connect() {
        McpError::from(err)
    } else {
        // The server may have received the message.
        McpError::ResponseLost(McpError::from(err).to_string())
    }
}

/// The session id that an answer to `initialize` assigns, if it is valid.
fn assigned_session_id(response: &Response) -> Option<String> {
    response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty() && v.bytes().all(|b| (0x21..=0x7e).contains(&b)))
        .map(str::to_owned)
}

/// Builds the `DELETE` that ends a session, independently of the transport.
struct SessionTerminator {
    client: Client,
    url: Url,
    headers: HeaderMap,
}

impl SessionTerminator {
    fn delete(&self, session: &str, protocol_version: Option<&str>) -> RequestBuilder {
        let mut headers = self.headers.clone();
        if let Ok(mut value) = HeaderValue::from_str(session) {
            value.set_sensitive(true);
            headers.insert(HeaderName::from_static(SESSION_HEADER), value);
        }
        if let Some(value) = protocol_version.and_then(|v| HeaderValue::from_str(v).ok()) {
            headers.insert(HeaderName::from_static(PROTOCOL_HEADER), value);
        }
        self.client
            .delete(self.url.clone())
            .timeout(DELETE_TIMEOUT)
            .headers(headers)
    }
}

/// An answer to `initialize`. Dropping it before [`Self::claim`] ends the
/// session on the server, because nobody else knows about it.
struct OpenedSession {
    response: Option<Response>,
    session_id: Option<String>,
    delete: Option<RequestBuilder>,
}

impl OpenedSession {
    fn new(response: Response, terminator: &SessionTerminator) -> Self {
        let session_id = response
            .status()
            .is_success()
            .then(|| assigned_session_id(&response))
            .flatten();
        let delete = session_id.as_deref().map(|id| terminator.delete(id, None));
        Self {
            response: Some(response),
            session_id,
            delete,
        }
    }

    /// Takes over the responsibility for ending the session.
    fn claim(&mut self) -> Option<String> {
        self.delete = None;
        self.session_id.take()
    }
}

impl Drop for OpenedSession {
    fn drop(&mut self) {
        if let Some(delete) = self.delete.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if let Err(err) = delete.send().await {
                    tracing::debug!(error = %err.without_url(), "unused mcp session DELETE failed");
                }
            });
        }
    }
}

async fn read_error_body(response: Response) -> Vec<u8> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        body.extend_from_slice(&chunk);
        if body.len() >= MAX_ERROR_BODY {
            break;
        }
    }
    body.truncate(MAX_ERROR_BODY);
    body
}

#[async_trait]
impl Transport for HttpTransport {
    async fn request(&self, id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        if *self.closed.borrow() {
            return Err(McpError::NotConnected("disconnected".into()));
        }
        let is_initialize = method == "initialize";
        let era = if is_initialize {
            PostEra::LegacyHandshake
        } else if let Some(version) = declared_version(params.as_ref()) {
            let mut headers =
                mirror::mirrored_headers(method, params.as_ref(), &lock(&self.tool_headers));
            if let Ok(version) = HeaderValue::from_str(version) {
                headers.insert(HeaderName::from_static(PROTOCOL_HEADER), version);
            }
            PostEra::Modern(headers)
        } else {
            PostEra::Legacy
        };
        if matches!(era, PostEra::Legacy) && self.handshake_incomplete() {
            // Nothing was sent, so the client may re-initialize and try again.
            return Err(McpError::SessionExpired);
        }
        // Decided by the era of this request, because the version probe is
        // sent before any version is negotiated.
        let resumable = match &era {
            PostEra::LegacyHandshake => true,
            PostEra::Legacy => self.has_legacy_session(),
            PostEra::Modern(_) => false,
        };
        let body = serde_json::to_string(&jsonrpc::request(id, method, params))?;
        let mut session = self.session_id();
        let response = if is_initialize {
            let mut opened = self.post_initialize(body).await?;
            if let Some(response) = opened.response.take_if(|r| !r.status().is_success()) {
                self.require_success(response, &era, false).await?;
            }
            // Only an accepted `initialize` replaces the previous session. If
            // the server is down, the old id is kept: the server answers it
            // with `404` once it is back, which starts the next attempt.
            {
                let mut state = lock(&self.state);
                // A shutdown sets `closed` before it takes the session out of
                // `state`. So either this sees it and `opened` ends the
                // session, or the shutdown finds the session and ends it.
                if *self.closed.borrow() {
                    return Err(McpError::NotConnected("disconnected".into()));
                }
                session = opened.claim();
                *state = SessionState {
                    session_id: session.clone(),
                    protocol_version: None,
                    handshake_incomplete: true,
                };
            }
            opened
                .response
                .take()
                .ok_or_else(|| McpError::Protocol("`initialize` was not accepted".into()))?
        } else {
            self.post(body, era, None).await?
        };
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
            self.read_sse_response(response, id, session, resumable)
                .await
        } else {
            Err(McpError::Protocol(format!(
                "unexpected response content type `{content_type}`"
            )))
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> McpResult<()> {
        if method == "notifications/initialized" && *self.closed.borrow() {
            return Err(McpError::NotConnected("disconnected".into()));
        }
        let body = serde_json::to_string(&jsonrpc::notification(method, params))?;
        tokio::time::timeout(
            NOTIFY_TIMEOUT,
            self.post(body, PostEra::Legacy, Some(NOTIFY_TIMEOUT)),
        )
        .await
        .map_err(|_| McpError::Timeout(NOTIFY_TIMEOUT))??;
        if method == "notifications/initialized" {
            lock(&self.state).handshake_incomplete = false;
        }
        Ok(())
    }

    fn binding(&self) -> TransportBinding {
        TransportBinding::StreamableHttp
    }

    async fn respond(&self, reply: Value) -> McpResult<()> {
        let body = serde_json::to_string(&reply)?;
        tokio::time::timeout(
            NOTIFY_TIMEOUT,
            self.post(body, PostEra::Legacy, Some(NOTIFY_TIMEOUT)),
        )
        .await
        .map_err(|_| McpError::Timeout(NOTIFY_TIMEOUT))?
        .map(|_| ())
    }

    fn set_protocol_version(&self, version: &str) {
        let mut state = lock(&self.state);
        if is_modern_version(version) {
            // Modern revisions have no sessions to resume, complete or delete.
            *state = SessionState::default();
        }
        state.protocol_version = Some(version.to_owned());
    }

    fn set_tool_header_bindings(&self, bindings: ToolHeaderBindings) {
        *lock(&self.tool_headers) = bindings;
    }

    fn open_server_stream(self: Arc<Self>) {
        self.spawn_server_stream();
    }

    fn stop_server_stream(&self) {
        self.abort_server_stream();
    }

    fn pause_server_stream(&self) {
        self.suspend_server_stream();
    }

    fn resume_server_stream(self: Arc<Self>) {
        self.reopen_paused_server_stream();
    }

    async fn shutdown(&self) {
        self.close_server_stream().await;
        let (session, protocol_version) = {
            let mut state = lock(&self.state);
            (state.session_id.take(), state.protocol_version.clone())
        };
        let Some(session) = session else {
            return;
        };
        if let Err(err) = self.ensure_target_resolved(DELETE_TIMEOUT).await {
            tracing::debug!(error = %err, "mcp session DELETE blocked by DNS policy");
            self.events.send_closed("disconnected".into());
            return;
        }
        let delete = self
            .session_terminator()
            .delete(&session, protocol_version.as_deref());
        // Servers may answer 405 when clients cannot terminate sessions.
        if let Err(err) = delete.send().await {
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
    fn sse_tracks_retry_and_ids_of_complete_events_only() {
        let mut p = SseParser::new(1024);
        assert!(p.last_event_id_header().is_none());
        // A priming event has no payload but sets the resume point.
        assert!(p.push(b"id: 1\nretry: 500\ndata:\n\n").unwrap().is_empty());
        assert_eq!(p.last_event_id(), b"1");
        assert_eq!(p.retry(), Some(Duration::from_millis(500)));

        // An event cut off by a disconnect must be replayed.
        assert!(p.push(b"id: 2\ndata: {\"par").unwrap().is_empty());
        assert_eq!(p.last_event_id(), b"1");
        p.start_new_connection();
        assert_eq!(p.push(b"data: x\n\n").unwrap(), vec![b"x".to_vec()]);
        assert_eq!(p.last_event_id(), b"1");

        // Invalid fields are ignored.
        p.push(b"retry: 5s\nretry:\nid: a\0b\n\n").unwrap();
        assert_eq!(p.retry(), Some(Duration::from_millis(500)));
        assert_eq!(p.last_event_id(), b"1");

        // An empty or oversized id leaves nothing to resume from.
        p.push(b"id\n\n").unwrap();
        assert!(p.last_event_id_header().is_none());
        let mut oversized = b"id: ".to_vec();
        oversized.resize(oversized.len() + MAX_EVENT_ID_BYTES + 1, b'x');
        let mut p2 = SseParser::new(4096);
        p2.push(b"id: 3\n\n").unwrap();
        p2.push(&oversized).unwrap();
        p2.push(b"\n\n").unwrap();
        assert!(p2.last_event_id_header().is_none());
    }

    #[test]
    fn only_session_based_revisions_are_legacy() {
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport = HttpTransport::new("https://example.com/mcp", &BTreeMap::new(), tx);
        let transport = transport.unwrap();
        assert!(transport.has_legacy_session(), "nothing negotiated yet");
        for version in crate::protocol::SUPPORTED_PROTOCOL_VERSIONS {
            transport.set_protocol_version(version);
            assert!(transport.has_legacy_session(), "{version}");
        }
        transport.set_protocol_version("2026-07-28");
        assert!(!transport.has_legacy_session());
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
}
