//! Shared HTTP plumbing: hardened clients, base-URL validation, sensitive
//! headers, status/error mapping with a single `Retry-After` retry, and the
//! generic SSE → [`StreamPart`] driver with idle timeout and cancellation.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use shale_core::provider::{ProviderKind, SecretKey};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{ProviderError, from_reqwest, redact, status_error};
use crate::sse::{SseEvent, SseParser};
use crate::traits::{PartStream, StreamPart};

/// TCP/TLS connect timeout for streaming clients.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time without receiving any bytes before a stream is aborted.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum bytes of an error response body that are read.
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Maximum bytes of a non-streaming JSON response (model lists).
pub const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Longest `Retry-After` wait honoured automatically before surfacing the error.
pub const MAX_AUTO_RETRY_WAIT_SECS: u64 = 10;
/// Total timeout for non-streaming metadata requests (model listing, health).
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(30);

/// Classification of a validated base URL host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostClass {
    Loopback,
    Private,
    Public,
}

/// A validated, normalized (no trailing `/`) base URL.
#[derive(Debug, Clone)]
pub(crate) struct BaseUrl {
    pub url: String,
    pub host_class: HostClass,
}

impl BaseUrl {
    /// Whether requests should bypass any system proxy (loopback / LAN hosts).
    pub fn bypass_proxy(&self) -> bool {
        matches!(self.host_class, HostClass::Loopback | HostClass::Private)
    }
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

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80 || v6.is_multicast()
        }
    }
}

fn is_blocked_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_blocked_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_blocked_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => {
            let norm = d.trim_end_matches('.').to_ascii_lowercase();
            matches!(
                norm.as_str(),
                "metadata.google.internal"
                    | "metadata.goog"
                    | "metadata.aws.internal"
                    | "instance-data"
                    | "169.254.169.254"
            )
        }
        None => true,
    }
}

fn classify_host(url: &Url) -> HostClass {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => classify_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => classify_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            if d == "localhost" || d.ends_with(".localhost") {
                HostClass::Loopback
            } else if d.ends_with(".local") || d.ends_with(".lan") || !d.contains('.') {
                HostClass::Private
            } else {
                HostClass::Public
            }
        }
        None => HostClass::Public,
    }
}

fn classify_ip(ip: IpAddr) -> HostClass {
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => HostClass::Loopback,
        IpAddr::V4(v4) if v4.is_private() => HostClass::Private,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify_ip(IpAddr::V4(v4));
            }
            if v6.is_loopback() {
                HostClass::Loopback
            } else if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                HostClass::Private
            } else {
                HostClass::Public
            }
        }
        _ => HostClass::Public,
    }
}

/// Validates and normalizes a provider base URL.
///
/// Rules: must parse; no control characters; scheme `http`/`https`; no
/// embedded credentials, query, or fragment; no link-local, unspecified,
/// multicast, or cloud metadata addresses; plain `http://` is only allowed for
/// loopback hosts, or for private-network LAN hosts on local providers
/// (Ollama / LM Studio). All non-loopback custom endpoints require `https://`.
pub(crate) fn validate_base_url(
    kind: ProviderKind,
    raw: &str,
    _has_key: bool,
) -> Result<BaseUrl, ProviderError> {
    let label = kind.display_name();
    if has_control_chars(raw) {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL must not contain control characters"
        )));
    }
    let trimmed = raw.trim();
    let candidate = if trimmed.is_empty() {
        kind.default_base_url()
    } else {
        trimmed
    };
    if candidate.is_empty() {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL is required"
        )));
    }
    let url = Url::parse(candidate)
        .map_err(|e| ProviderError::InvalidConfig(format!("{label}: invalid base URL ({e})")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: unsupported URL scheme `{other}` (use http or https)"
            )));
        }
    }
    if !url.username().is_empty() || url.password().is_some() || authority_has_at(candidate) {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL must not embed credentials; store the key in the keychain"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL must not contain a query string or fragment"
        )));
    }
    if url.host().is_none() {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL has no host"
        )));
    }
    if is_blocked_host(&url) {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL points to a blocked link-local, unspecified, or metadata address"
        )));
    }
    let host_class = classify_host(&url);
    if url.scheme() == "http" {
        let allowed = match host_class {
            HostClass::Loopback => true,
            HostClass::Private => kind.is_local(),
            HostClass::Public => false,
        };
        if !allowed {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: plain http:// is only allowed for loopback endpoints; use https://"
            )));
        }
    }
    let normalized = candidate.trim_end_matches('/').to_owned();
    Ok(BaseUrl {
        url: normalized,
        host_class,
    })
}

/// Builds a hardened `reqwest` client: connect timeout, no redirects, no
/// compression (keeps SSE unbuffered), optional proxy bypass.
pub(crate) fn build_client(
    bypass_proxy: bool,
    total_timeout: Option<Duration>,
    connect_timeout: Duration,
) -> Result<reqwest::Client, ProviderError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Shale/", env!("CARGO_PKG_VERSION")));
    if let Some(t) = total_timeout {
        builder = builder.timeout(t);
    }
    if bypass_proxy {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|e| {
        ProviderError::InvalidConfig(format!("failed to build HTTP client: {}", e.without_url()))
    })
}

/// Builds a header value from secret material and marks it sensitive.
///
/// The temporary formatted string is wrapped in a [`SecretKey`] so it is zeroed
/// on drop.
pub(crate) fn sensitive_header(
    prefix: &str,
    key: &SecretKey,
    label: &str,
) -> Result<HeaderValue, ProviderError> {
    let tmp = SecretKey::new(format!("{prefix}{}", key.expose()));
    let mut value = HeaderValue::from_str(tmp.expose()).map_err(|_| {
        ProviderError::InvalidConfig(format!(
            "{label}: API key contains characters that are not valid in an HTTP header"
        ))
    })?;
    value.set_sensitive(true);
    Ok(value)
}

/// Parses a `Retry-After` header expressed in seconds.
pub(crate) fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(|s| s.ceil() as u64)
}

/// Reads at most `limit` bytes of a response body as lossy UTF-8.
pub(crate) async fn read_body_capped(mut resp: reqwest::Response, limit: usize) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = limit.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Request context used for error labelling and scrubbing.
pub(crate) struct ReqCtx<'a> {
    pub label: &'a str,
    pub secret: Option<&'a SecretKey>,
}

/// Sends a request, mapping non-success statuses to scrubbed errors.
///
/// On 429/503/529 with a `Retry-After` of at most
/// [`MAX_AUTO_RETRY_WAIT_SECS`], waits (cancellably) and retries once.
pub(crate) async fn send_request<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut retried = false;
    loop {
        let fut = make().send();
        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            r = fut => r.map_err(|e| from_reqwest(e, ctx.label, ctx.secret))?,
        };
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let retry_after = retry_after_secs(resp.headers());
        let body = read_body_capped(resp, MAX_ERROR_BODY_BYTES).await;
        let err = status_error(ctx.label, status.as_u16(), &body, retry_after, ctx.secret);
        let retryable = matches!(status.as_u16(), 429 | 503 | 529);
        if !retried
            && retryable
            && let Some(wait) = retry_after.filter(|s| *s <= MAX_AUTO_RETRY_WAIT_SECS)
        {
            retried = true;
            tracing::debug!(
                provider = ctx.label,
                wait_secs = wait,
                "retrying after rate limit"
            );
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                () = tokio::time::sleep(Duration::from_secs(wait)) => {}
            }
            continue;
        }
        return Err(err);
    }
}

/// Performs a GET and parses a JSON body (capped), with status mapping.
pub(crate) async fn get_json<F>(
    make: F,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let cancel = CancellationToken::new();
    let resp = send_request(make, ctx, &cancel).await?;
    let body = read_body_capped(resp, MAX_JSON_BODY_BYTES).await;
    serde_json::from_str(&body).map_err(|e| {
        ProviderError::Protocol(format!(
            "{}: invalid JSON in response ({})",
            ctx.label,
            redact(&e.to_string(), ctx.secret)
        ))
    })
}

/// Boxed stream of raw body bytes with errors already scrubbed.
pub(crate) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send>>;

/// Converts a response body into a scrubbed [`ByteStream`].
pub(crate) fn byte_stream(
    resp: reqwest::Response,
    label: &'static str,
    secret: Option<SecretKey>,
) -> ByteStream {
    Box::pin(
        resp.bytes_stream()
            .map(move |r| r.map_err(|e| from_reqwest(e, label, secret.as_ref()))),
    )
}

/// Control flow returned by an [`SseDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    Done,
}

/// Provider-specific translation of SSE events into [`StreamPart`]s.
pub(crate) trait SseDecoder: Send + 'static {
    /// Handles one SSE event. Returning `Flow::Done` ends the stream (the
    /// decoder must have emitted its final parts).
    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<Flow, ProviderError>;

    /// Called once at EOF if the decoder never returned `Flow::Done`.
    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError>;
}

struct DriveState<D> {
    bytes: ByteStream,
    parser: SseParser,
    decoder: D,
    cancel: CancellationToken,
    idle: Duration,
    label: &'static str,
    queue: VecDeque<StreamPart>,
    pending_err: Option<ProviderError>,
    done: bool,
    events: Vec<SseEvent>,
}

enum Step {
    Cancelled,
    IdleTimeout,
    Chunk(Option<Result<Bytes, ProviderError>>),
}

impl<D: SseDecoder> DriveState<D> {
    fn handle_events(&mut self) {
        let events = std::mem::take(&mut self.events);
        for ev in events {
            match self.decoder.on_event(ev, &mut self.queue) {
                Ok(Flow::Continue) => {}
                Ok(Flow::Done) => {
                    self.done = true;
                    return;
                }
                Err(e) => {
                    self.pending_err = Some(e);
                    self.done = true;
                    return;
                }
            }
        }
    }

    fn handle_eof(&mut self) {
        if let Some(ev) = self.parser.finish() {
            self.events.push(ev);
            self.handle_events();
            if self.done {
                return;
            }
        }
        if let Err(e) = self.decoder.on_eof(&mut self.queue) {
            self.pending_err = Some(e);
        }
        self.done = true;
    }
}

/// Drives an SSE byte stream through `decoder`, yielding [`StreamPart`]s.
///
/// Ends after the decoder signals completion, at EOF, on the first error, on
/// cancellation (yielding [`ProviderError::Cancelled`]), or after `idle`
/// without bytes. Dropping the returned stream closes the connection.
pub(crate) fn drive_sse<D: SseDecoder>(
    bytes: ByteStream,
    decoder: D,
    cancel: CancellationToken,
    idle: Duration,
    label: &'static str,
) -> PartStream {
    let state = DriveState {
        bytes,
        parser: SseParser::new(),
        decoder,
        cancel,
        idle,
        label,
        queue: VecDeque::new(),
        pending_err: None,
        done: false,
        events: Vec::new(),
    };
    Box::pin(futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(part) = st.queue.pop_front() {
                return Some((Ok(part), st));
            }
            if let Some(err) = st.pending_err.take() {
                st.done = true;
                return Some((Err(err), st));
            }
            if st.done {
                return None;
            }
            let cancel = st.cancel.clone();
            let step = tokio::select! {
                biased;
                () = cancel.cancelled() => Step::Cancelled,
                r = tokio::time::timeout(st.idle, st.bytes.next()) => match r {
                    Ok(chunk) => Step::Chunk(chunk),
                    Err(_) => Step::IdleTimeout,
                },
            };
            match step {
                Step::Cancelled => {
                    st.queue.clear();
                    st.pending_err = Some(ProviderError::Cancelled);
                    st.done = true;
                }
                Step::IdleTimeout => {
                    st.pending_err = Some(ProviderError::Network(format!(
                        "{}: no data received for {}s",
                        st.label,
                        st.idle.as_secs()
                    )));
                    st.done = true;
                }
                Step::Chunk(Some(Ok(bytes))) => {
                    let mut events = std::mem::take(&mut st.events);
                    match st.parser.push_into(&bytes, &mut events) {
                        Ok(()) => {
                            st.events = events;
                            st.handle_events();
                        }
                        Err(e) => {
                            st.pending_err = Some(e);
                            st.done = true;
                        }
                    }
                }
                Step::Chunk(Some(Err(e))) => {
                    st.pending_err = Some(e);
                    st.done = true;
                }
                Step::Chunk(None) => st.handle_eof(),
            }
        }
    }))
}

/// Joins a base URL and a path segment with exactly one `/`.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_validation() {
        let ok = validate_base_url(ProviderKind::OpenAi, "", true).unwrap();
        assert_eq!(ok.url, "https://api.openai.com/v1");
        assert_eq!(ok.host_class, HostClass::Public);
        assert!(validate_base_url(ProviderKind::OpenAiCompatible, "", false).is_err());
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "http://api.example.com/v1",
                true
            )
            .is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "http://127.0.0.1:8000/v1/",
                true
            )
            .is_ok()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "http://192.168.1.5:8000/v1",
                false
            )
            .is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "https://192.168.1.5:8000/v1",
                false
            )
            .is_ok()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "http://192.168.1.5:8000/v1",
                true
            )
            .is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "https://169.254.169.254/latest/meta-data",
                false
            )
            .is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "https://[fe80::1]/v1",
                false
            )
            .is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "http://0.0.0.0:8000/v1",
                false
            )
            .is_err()
        );
        assert!(
            validate_base_url(ProviderKind::OpenAiCompatible, "http://[::]:8000/v1", false)
                .is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::OpenAiCompatible,
                "http://[::1]:8000/v1",
                false
            )
            .is_ok()
        );
        assert!(validate_base_url(ProviderKind::Ollama, "http://192.168.1.5:11434", false).is_ok());
        assert!(
            validate_base_url(ProviderKind::OpenAi, "https://u:p@api.openai.com/v1", true).is_err()
        );
        assert!(
            validate_base_url(
                ProviderKind::Google,
                "https://x.googleapis.com/v1beta?key=abc",
                true
            )
            .is_err()
        );
        assert!(validate_base_url(ProviderKind::OpenAi, "ftp://x", true).is_err());
        assert!(validate_base_url(ProviderKind::OpenAi, "not a url", true).is_err());
    }

    #[test]
    fn sensitive_header_marks_value() {
        let key = SecretKey::new("abc");
        let hv = sensitive_header("Bearer ", &key, "OpenAI").unwrap();
        assert!(hv.is_sensitive());
        assert!(!format!("{hv:?}").contains("abc"));
        assert!(sensitive_header("", &SecretKey::new("bad\nkey"), "X").is_err());
    }
}
