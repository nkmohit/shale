//! Shared HTTP plumbing: hardened clients, base-URL validation, sensitive
//! headers, status/error mapping with bounded transient retries (`Retry-After`
//! and jittered exponential backoff), strict JSON body reading, and the generic
//! SSE → [`StreamPart`] driver with idle timeout, cancellation, and replay of
//! streams in which the server reports a transient error before any output.
//! Streaming requests also get a response-header deadline, since the idle
//! timeout only starts once headers have arrived.

use std::collections::VecDeque;
use std::error::Error as StdError;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::dns::Resolve;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::Value;
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};
use shale_net::{
    DnsPolicy, DnsProxyGuard, PreflightError, ProxyCheck, SystemDnsResolver, SystemProxySnapshot,
    ValidatingDnsResolver, apply_os_proxy, apply_trust_roots, authority_has_at, has_control_chars,
    is_blocked_host, is_loopback_host, is_private_network_host, proxy_host,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{
    ProviderError, extract_error_message, from_reqwest, is_transient_status, redact, status_error,
    truncate_message,
};
use crate::sse::{SseEvent, SseParser};
use crate::traits::{PartStream, StreamPart};

/// TCP/TLS connect timeout for streaming clients.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time without receiving any bytes before a stream is aborted.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum bytes of an error response body that are read.
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Maximum time spent reading a non-success response body before aborting it.
pub const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum bytes of a non-streaming JSON response (model lists).
pub const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Longest `Retry-After` wait honoured automatically before surfacing the error.
pub const MAX_AUTO_RETRY_WAIT_SECS: u64 = 10;
/// Upper bound applied to parsed `Retry-After` values (24 hours).
pub const MAX_RETRY_AFTER_SECS: u64 = 86_400;
/// Maximum number of automatic retries per request for transient failures: HTTP
/// `429`, `500`, `502`, `503`, `504` and `529`, connections dropped before a
/// response, and streams in which the server reports such an error before any
/// output.
pub const MAX_TRANSIENT_RETRIES: u32 = 3;
/// Base delay (milliseconds) for exponential backoff when `Retry-After` is absent.
const INITIAL_RETRY_BACKOFF_MS: u64 = 250;
/// Most bytes kept from a `200` response that has not produced an SSE event, used
/// to explain what the server sent instead of a stream.
const MAX_UNDECODED_BODY_BYTES: usize = 1024 * 1024;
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

    /// Connect-time [`DnsPolicy`] corresponding to this validated endpoint.
    pub fn dns_policy(&self, kind: ProviderKind) -> DnsPolicy {
        match self.host_class {
            HostClass::Loopback => DnsPolicy::LoopbackOnly,
            HostClass::Private => {
                if kind.is_local() {
                    DnsPolicy::LocalNetwork
                } else {
                    DnsPolicy::PrivateOrPublic
                }
            }
            HostClass::Public => DnsPolicy::PublicOnly,
        }
    }
}

pub(crate) fn classify_host(url: &Url) -> HostClass {
    if is_loopback_host(url) {
        HostClass::Loopback
    } else if is_private_network_host(url) {
        HostClass::Private
    } else {
        HostClass::Public
    }
}

/// Returns whether `raw` points at this computer or the local network, by the
/// same host rules that the chat clients use. Anything unclear counts as hosted.
#[must_use]
pub fn is_local_network_url(raw: &str) -> bool {
    Url::parse(raw.trim()).is_ok_and(|url| {
        matches!(
            classify_host(&url),
            HostClass::Loopback | HostClass::Private
        )
    })
}

/// Like [`is_local_network_url`], but accepts names only when they always mean
/// this computer. Other local names can resolve to a public address.
pub(crate) fn is_local_address(raw: &str) -> bool {
    Url::parse(raw.trim()).is_ok_and(|url| match classify_host(&url) {
        HostClass::Loopback => true,
        HostClass::Private => !matches!(url.host(), Some(url::Host::Domain(_))),
        _ => false,
    })
}

/// Validates and normalizes a provider base URL.
///
/// Rules: must parse; no control characters; scheme `http`/`https`; no
/// embedded credentials, query, or fragment; no link-local, unspecified,
/// CGNAT, reserved, transition, multicast, or cloud metadata addresses; plain
/// `http://` is only allowed for loopback hosts, or for private-network LAN
/// hosts on local providers (Ollama / LM Studio). All non-loopback custom
/// endpoints require `https://`.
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

/// Whether this provider base URL points to a program on this machine. That
/// program may still pass requests on, as a LiteLLM gateway does. An empty `raw`
/// means the provider's default URL. Invalid URLs return `false`, as do LAN
/// hosts, which are a different machine even for Ollama and LM Studio.
#[must_use]
pub fn is_loopback_base_url(kind: ProviderKind, raw: &str) -> bool {
    validate_base_url(kind, raw, false).is_ok_and(|base| base.host_class == HostClass::Loopback)
}

/// Whether outbound requests may traverse a proxy.
///
/// `Direct` installs `.no_proxy()` so connect-time DNS validation sees the
/// target. `System` keeps reqwest's env proxy, or installs the OS-configured
/// one, and preflights targets the snapshot says would be proxied. `Explicit`
/// is the hermetic test path: an injected proxy, with every domain target
/// validated before connect.
#[derive(Clone)]
pub(crate) enum ProxyMode {
    Direct,
    System(SystemProxySnapshot),
    Explicit {
        proxy: reqwest::Proxy,
        host: Option<String>,
    },
}

impl ProxyMode {
    pub(crate) fn direct() -> Self {
        Self::Direct
    }

    pub(crate) fn system() -> Self {
        Self::System(SystemProxySnapshot::from_env())
    }

    /// Parses `raw` as a proxy URL for every scheme.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] when `raw` is not a usable
    /// proxy URL. The value is omitted from the error because it may embed
    /// credentials.
    pub(crate) fn explicit(raw: &str) -> Result<Self, ProviderError> {
        let proxy = reqwest::Proxy::all(raw)
            .map_err(|_| ProviderError::InvalidConfig("proxy URL is not valid".to_owned()))?;
        Ok(Self::Explicit {
            proxy,
            host: proxy_host(raw),
        })
    }
}

/// Reqwest client plus the guard that validates proxied target hostnames.
///
/// Requests are sent through [`HardenedClient::get`] / [`HardenedClient::post`]
/// and [`HardenedRequest::send`], which always preflight. The inner client is
/// not exposed, so a caller cannot `get(url).send()` on a raw reqwest client
/// and skip the check.
#[derive(Clone)]
pub(crate) struct HardenedClient {
    client: reqwest::Client,
    /// Sends the proxied requests when the proxy is configured by name. Only
    /// this client's resolver accepts the proxy's hostname on loopback or a
    /// private address, so a direct request to that hostname stays restricted.
    proxied_client: Option<reqwest::Client>,
    guard: DnsProxyGuard,
    /// Bounds proxied target DNS. Total request timeout when the client has
    /// one, otherwise the connect timeout.
    dns_timeout: Duration,
}

impl std::fmt::Debug for HardenedClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardenedClient")
            .field("guard", &self.guard)
            .field("dns_timeout", &self.dns_timeout)
            .finish_non_exhaustive()
    }
}

/// Failure while building or sending a [`HardenedRequest`].
#[derive(Debug)]
pub(crate) enum HttpSendError {
    /// Target DNS was rejected or timed out before a socket was opened.
    Preflight(PreflightError),
    /// The request could not be built or the transport failed.
    Transport(reqwest::Error),
}

/// Request builder that preflights the target before `send`.
pub(crate) struct HardenedRequest {
    client: HardenedClient,
    builder: reqwest::RequestBuilder,
}

impl HardenedRequest {
    pub(crate) fn headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.builder = self.builder.headers(headers);
        self
    }

    pub(crate) fn header(mut self, name: &'static str, value: &'static str) -> Self {
        self.builder = self.builder.header(name, value);
        self
    }

    pub(crate) fn json<T: serde::Serialize + ?Sized>(mut self, body: &T) -> Self {
        self.builder = self.builder.json(body);
        self
    }

    /// Sends a pre-encoded body. The caller sets the matching `Content-Type`.
    pub(crate) fn body(mut self, body: Bytes) -> Self {
        self.builder = self.builder.body(body);
        self
    }

    /// Sets a per-request total timeout covering both proxied DNS preflight
    /// and the HTTP request/response lifecycle.
    pub(crate) fn timeout(mut self, timeout: Duration) -> Self {
        self.builder = self.builder.timeout(timeout);
        self
    }

    /// Builds the request, validates a proxied target, then sends it.
    ///
    /// # Errors
    /// Returns [`HttpSendError::Preflight`] when DNS policy rejects the target
    /// or the lookup exceeds the request/client timeout, and
    /// [`HttpSendError::Transport`] when reqwest fails.
    pub(crate) async fn send(self) -> Result<reqwest::Response, HttpSendError> {
        let request = self.builder.build().map_err(HttpSendError::Transport)?;
        self.client.execute(request).await
    }
}

impl HardenedClient {
    /// Starts a GET that preflights on [`HardenedRequest::send`].
    pub(crate) fn get(&self, url: impl reqwest::IntoUrl) -> HardenedRequest {
        HardenedRequest {
            client: self.clone(),
            builder: self.client.get(url),
        }
    }

    /// Starts a POST that preflights on [`HardenedRequest::send`].
    pub(crate) fn post(&self, url: impl reqwest::IntoUrl) -> HardenedRequest {
        HardenedRequest {
            client: self.clone(),
            builder: self.client.post(url),
        }
    }

    /// Starts a DELETE that preflights on [`HardenedRequest::send`].
    pub(crate) fn delete(&self, url: impl reqwest::IntoUrl) -> HardenedRequest {
        HardenedRequest {
            client: self.clone(),
            builder: self.client.delete(url),
        }
    }

    /// Validates `url` when a proxy would resolve it instead of this client.
    ///
    /// # Errors
    /// Returns the validating resolver's error. Direct connections return `Ok`
    /// and stay pinned by connect-time DNS.
    pub(crate) async fn preflight(&self, url: &Url) -> Result<(), PreflightError> {
        self.guard.preflight(url, self.dns_timeout).await
    }

    /// Validates `url` with an explicit `timeout` when a proxy would resolve it
    /// instead of this client.
    ///
    /// # Errors
    /// Returns the validating resolver's error. Direct connections return `Ok`
    /// and stay pinned by connect-time DNS.
    pub(crate) async fn preflight_with_timeout(
        &self,
        url: &Url,
        timeout: Duration,
    ) -> Result<(), PreflightError> {
        self.guard.preflight(url, timeout).await
    }

    async fn execute(
        &self,
        mut request: reqwest::Request,
    ) -> Result<reqwest::Response, HttpSendError> {
        if let Some(req_timeout) = request.timeout().copied() {
            let started = tokio::time::Instant::now();
            self.preflight_with_timeout(request.url(), req_timeout)
                .await
                .map_err(HttpSendError::Preflight)?;
            let remaining = req_timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() && !req_timeout.is_zero() {
                return Err(HttpSendError::Preflight(PreflightError::TimedOut {
                    timeout: req_timeout,
                }));
            }
            *request.timeout_mut() = Some(remaining);
        } else {
            self.preflight(request.url())
                .await
                .map_err(HttpSendError::Preflight)?;
        }
        let client = match &self.proxied_client {
            Some(proxied) if self.guard.is_proxied(request.url()) => proxied,
            _ => &self.client,
        };
        client
            .execute(request)
            .await
            .map_err(HttpSendError::Transport)
    }
}

static LOOPBACK_DISCOVERY_CLIENT: OnceLock<HardenedClient> = OnceLock::new();
static LOCAL_NETWORK_DISCOVERY_CLIENT: OnceLock<HardenedClient> = OnceLock::new();

/// Returns a lazily initialized shared direct (`.no_proxy()`) [`HardenedClient`]
/// for strict-loopback local-runtime discovery (`DnsPolicy::LoopbackOnly`).
///
/// The shared client has no fixed total timeout; callers must bound each probe
/// with [`HardenedRequest::timeout`]. It does not read the OS certificate store.
pub(crate) fn shared_loopback_discovery_client() -> Result<&'static HardenedClient, ProviderError> {
    shared_discovery_client(&LOOPBACK_DISCOVERY_CLIENT, DnsPolicy::LoopbackOnly)
}

/// Returns a lazily initialized shared direct (`.no_proxy()`) [`HardenedClient`]
/// for local-network server auto-detection (`DnsPolicy::LocalNetwork`).
///
/// The shared client has no fixed total timeout; callers must bound each probe
/// with [`HardenedRequest::timeout`]. It does not read the OS certificate store.
pub(crate) fn shared_local_network_discovery_client()
-> Result<&'static HardenedClient, ProviderError> {
    shared_discovery_client(&LOCAL_NETWORK_DISCOVERY_CLIENT, DnsPolicy::LocalNetwork)
}

fn shared_discovery_client(
    slot: &'static OnceLock<HardenedClient>,
    policy: DnsPolicy,
) -> Result<&'static HardenedClient, ProviderError> {
    if let Some(client) = slot.get() {
        return Ok(client);
    }
    // Runs at every start, on an async worker, and probes plain `http://`
    // addresses, so it must not pay for reading the OS certificate store.
    let built = build_client_with_roots(
        TrustRoots::Bundled,
        ProxyMode::direct(),
        None,
        CONNECT_TIMEOUT,
        policy,
        None,
    )?;
    let _ = slot.set(built);
    slot.get().ok_or_else(|| {
        ProviderError::InvalidConfig("failed to initialize shared discovery HTTP client".to_owned())
    })
}

/// Builds a hardened `reqwest` client: connect timeout, connect-time DNS
/// validation ([`ValidatingDnsResolver`]), no redirects, no compression (keeps
/// SSE unbuffered), optional proxy bypass.
#[cfg(test)]
pub(crate) fn build_client(
    bypass_proxy: bool,
    total_timeout: Option<Duration>,
    connect_timeout: Duration,
    policy: DnsPolicy,
) -> Result<HardenedClient, ProviderError> {
    let mode = if bypass_proxy {
        ProxyMode::direct()
    } else {
        ProxyMode::system()
    };
    build_hardened_client(mode, total_timeout, connect_timeout, policy, None)
}

/// Builds the streaming and metadata clients for one provider endpoint.
///
/// Custom resolvers without an explicit proxy are direct (`.no_proxy()`). That
/// keeps connect-time DNS tests hermetic when `HTTPS_PROXY` is set in the
/// environment. Production clients (`resolver == None`) still honor a system
/// proxy for public endpoints and preflight the target hostname first.
pub(crate) fn build_provider_clients(
    bypass_proxy: bool,
    explicit_proxy: Option<&str>,
    policy: DnsPolicy,
    resolver: Option<Arc<dyn Resolve>>,
) -> Result<(HardenedClient, HardenedClient), ProviderError> {
    let mode = if let Some(raw) = explicit_proxy {
        ProxyMode::explicit(raw)?
    } else if bypass_proxy || resolver.is_some() {
        ProxyMode::direct()
    } else {
        ProxyMode::system()
    };
    build_client_pair(mode, policy, resolver)
}

fn build_client_pair(
    mode: ProxyMode,
    policy: DnsPolicy,
    resolver: Option<Arc<dyn Resolve>>,
) -> Result<(HardenedClient, HardenedClient), ProviderError> {
    let stream = build_hardened_client(
        mode.clone(),
        None,
        CONNECT_TIMEOUT,
        policy,
        resolver.as_ref().map(Arc::clone),
    )?;
    let meta = build_hardened_client(
        mode,
        Some(METADATA_TIMEOUT),
        CONNECT_TIMEOUT,
        policy,
        resolver,
    )?;
    Ok((stream, meta))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ClientPoolKey {
    bypass_proxy: bool,
    policy: DnsPolicy,
    /// `None` for direct clients, which no proxy setting affects.
    proxy_fingerprint: Option<[u8; 32]>,
}

/// Proxy settings of this process, read once so that a client and the cache key
/// it is stored under can never come from two different states.
///
/// The settings of the OS can change while Shale runs. Compare
/// [`Self::fingerprint`] to find out whether a client is still current.
#[derive(Clone)]
pub struct ProxySettings {
    snapshot: SystemProxySnapshot,
    fingerprint: [u8; 32],
}

impl std::fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySettings").finish_non_exhaustive()
    }
}

impl ProxySettings {
    /// Reads the proxy environment variables and, when none is set, the OS
    /// network settings. The OS query can block, so call this from a blocking
    /// thread.
    #[must_use]
    pub fn read() -> Self {
        Self::from_snapshot(SystemProxySnapshot::from_env())
    }

    fn from_snapshot(snapshot: SystemProxySnapshot) -> Self {
        let fingerprint = proxy_fingerprint(&snapshot);
        Self {
            snapshot,
            fingerprint,
        }
    }

    /// SHA-256 of the settings. It changes whenever they do.
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }
}

/// Returns `true` when requests to this provider may go through a proxy, so its
/// client has to be rebuilt when the [`ProxySettings`] change. Local providers
/// and hosts on the user's own network are always dialed directly.
#[must_use]
pub fn honors_proxy_settings(config: &ProviderConfig) -> bool {
    !config.kind.is_local()
        && validate_base_url(config.kind, &config.base_url, false)
            .is_ok_and(|base| !base.bypass_proxy())
}

/// Computes a SHA-256 fingerprint of the process proxy environment variables
/// inspected by `reqwest`, plus the OS proxy settings when they apply, so proxy
/// URLs/credentials are never retained in pool keys while any proxy change still
/// produces a fresh client.
fn proxy_fingerprint(snapshot: &SystemProxySnapshot) -> [u8; 32] {
    const VARS: &[&str] = &[
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ];
    let mut buf = Vec::new();
    for name in VARS {
        buf.extend_from_slice(name.as_bytes());
        buf.push(b'=');
        match std::env::var_os(name) {
            Some(val) => {
                buf.push(1);
                buf.extend_from_slice(val.as_encoded_bytes());
            }
            None => {
                buf.push(0);
            }
        }
        buf.push(0);
    }
    // `OsProxySettings` never holds credentials, so its debug form is safe here.
    buf.extend_from_slice(format!("{:?}", snapshot.os_proxy()).as_bytes());
    crate::updater::sha256(&buf)
}

/// Which form of a base URL answered, keyed by its `(preferred, as typed)` pair.
type UrlForms = std::collections::HashMap<(String, String), Arc<AtomicU8>>;

/// Scoped pool of hardened `(stream, meta)` HTTP client pairs keyed by
/// `(bypass_proxy, DnsPolicy, proxy fingerprint)`.
///
/// Reusing an `HttpClientPool` across provider constructions avoids rebuilding
/// TLS root stores and TCP/HTTP2 connection pools while strictly segregating
/// clients by [`DnsPolicy`] and proxy mode so connect-time DNS pinning
/// ([`ValidatingDnsResolver`]) and SSRF invariants are preserved.
#[derive(Debug, Default)]
pub struct HttpClientPool {
    entries: Arc<
        std::sync::Mutex<
            std::collections::HashMap<ClientPoolKey, (HardenedClient, HardenedClient)>,
        >,
    >,
    /// Which URL form answered, for each [`FallbackUrl`] whose client is rebuilt
    /// for every use and so cannot remember it itself.
    url_forms: Arc<std::sync::Mutex<UrlForms>>,
    /// Settings every new client uses. `None` reads them on each lookup.
    proxy: Option<ProxySettings>,
}

impl HttpClientPool {
    /// Creates an empty scoped HTTP client pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a handle to the same clients that uses `proxy` instead of reading
    /// the settings again, so the caller knows which settings a client has.
    #[must_use]
    pub fn with_proxy_settings(&self, proxy: ProxySettings) -> Self {
        Self {
            entries: Arc::clone(&self.entries),
            url_forms: Arc::clone(&self.url_forms),
            proxy: Some(proxy),
        }
    }

    /// Returns the number of cached `(stream, meta)` client pairs in this pool.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Returns `true` if no clients have been cached in this pool yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a cloned `(stream, meta)` [`HardenedClient`] pair matching
    /// `(bypass_proxy, policy)`, building and caching it on first use.
    pub(crate) fn get_or_build(
        &self,
        bypass_proxy: bool,
        policy: DnsPolicy,
    ) -> Result<(HardenedClient, HardenedClient), ProviderError> {
        let proxy = (!bypass_proxy).then(|| self.proxy.clone().unwrap_or_else(ProxySettings::read));
        let key = ClientPoolKey {
            bypass_proxy,
            policy,
            proxy_fingerprint: proxy.as_ref().map(ProxySettings::fingerprint),
        };
        {
            let guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((stream, meta)) = guard.get(&key) {
                return Ok((stream.clone(), meta.clone()));
            }
        }
        // Built from the settings in the key. Reading them again here could store
        // a client for the new settings under the key of the old ones.
        let mode = proxy.map_or(ProxyMode::Direct, |proxy| ProxyMode::System(proxy.snapshot));
        let built = build_client_pair(mode, policy, None)?;
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Clients for earlier proxy settings are not looked up again unless the
        // user switches back. Dropping them closes their idle connections.
        guard.retain(|other, _| {
            other.proxy_fingerprint.is_none()
                || key.proxy_fingerprint.is_none()
                || other.proxy_fingerprint == key.proxy_fingerprint
        });
        let entry = guard.entry(key).or_insert(built);
        Ok((entry.0.clone(), entry.1.clone()))
    }

    /// Makes `url` share what earlier clients from this pool learned about the
    /// same pair of URLs.
    pub(crate) fn share_url_form(&self, url: &mut FallbackUrl) {
        let Some(as_typed) = url.as_typed.clone() else {
            return;
        };
        let mut forms = self
            .url_forms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let shared = forms
            .entry((url.preferred.clone(), as_typed))
            .or_insert_with(|| Arc::clone(&url.answered));
        url.answered = Arc::clone(shared);
    }
}

/// Certificate authorities a client accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrustRoots {
    /// The OS certificate store and the bundled Mozilla roots. The first use in
    /// a process reads the store, which can block for hundreds of milliseconds.
    OsStore,
    /// Only the bundled Mozilla roots.
    Bundled,
}

/// Builds a hardened client with an explicit [`ProxyMode`] that trusts the OS
/// certificate store. Call it from a blocking thread, see [`apply_trust_roots`].
pub(crate) fn build_hardened_client(
    mode: ProxyMode,
    total_timeout: Option<Duration>,
    connect_timeout: Duration,
    policy: DnsPolicy,
    resolver: Option<Arc<dyn Resolve>>,
) -> Result<HardenedClient, ProviderError> {
    build_client_with_roots(
        TrustRoots::OsStore,
        mode,
        total_timeout,
        connect_timeout,
        policy,
        resolver,
    )
}

fn build_client_with_roots(
    roots: TrustRoots,
    mode: ProxyMode,
    total_timeout: Option<Duration>,
    connect_timeout: Duration,
    policy: DnsPolicy,
    resolver: Option<Arc<dyn Resolve>>,
) -> Result<HardenedClient, ProviderError> {
    let inner: Arc<dyn Resolve> = match resolver {
        Some(resolver) => resolver,
        None => Arc::new(SystemDnsResolver),
    };
    let check = match &mode {
        ProxyMode::Direct => ProxyCheck::Never,
        ProxyMode::System(snapshot) => ProxyCheck::System(snapshot.clone()),
        ProxyMode::Explicit { host, .. } => ProxyCheck::Always {
            proxy_host: host.clone(),
        },
    };
    let guard = DnsProxyGuard::new(inner, policy, check);
    let build = |resolver: Arc<ValidatingDnsResolver>| {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .user_agent(concat!("Shale/", env!("CARGO_PKG_VERSION")));
        if let Some(timeout) = total_timeout {
            builder = builder.timeout(timeout);
        }
        if roots == TrustRoots::OsStore {
            builder = apply_trust_roots(builder);
        }
        match &mode {
            ProxyMode::Direct => builder = builder.no_proxy(),
            ProxyMode::System(snapshot) => builder = apply_os_proxy(builder, snapshot),
            ProxyMode::Explicit { proxy, .. } => builder = builder.proxy(proxy.clone()),
        }
        builder.build().map_err(|err| {
            ProviderError::InvalidConfig(format!(
                "failed to build HTTP client: {}",
                err.without_url()
            ))
        })
    };
    Ok(HardenedClient {
        client: build(guard.target_resolver())?,
        proxied_client: guard.proxy_resolver().map(build).transpose()?,
        guard,
        dns_timeout: total_timeout.unwrap_or(connect_timeout),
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

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_month(mon: &str) -> Option<u8> {
    if mon.eq_ignore_ascii_case("jan") {
        Some(1)
    } else if mon.eq_ignore_ascii_case("feb") {
        Some(2)
    } else if mon.eq_ignore_ascii_case("mar") {
        Some(3)
    } else if mon.eq_ignore_ascii_case("apr") {
        Some(4)
    } else if mon.eq_ignore_ascii_case("may") {
        Some(5)
    } else if mon.eq_ignore_ascii_case("jun") {
        Some(6)
    } else if mon.eq_ignore_ascii_case("jul") {
        Some(7)
    } else if mon.eq_ignore_ascii_case("aug") {
        Some(8)
    } else if mon.eq_ignore_ascii_case("sep") {
        Some(9)
    } else if mon.eq_ignore_ascii_case("oct") {
        Some(10)
    } else if mon.eq_ignore_ascii_case("nov") {
        Some(11)
    } else if mon.eq_ignore_ascii_case("dec") {
        Some(12)
    } else {
        None
    }
}

fn is_short_weekday(s: &str) -> bool {
    ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .any(|d| s.eq_ignore_ascii_case(d))
}

fn is_long_weekday(s: &str) -> bool {
    [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ]
    .iter()
    .any(|d| s.eq_ignore_ascii_case(d))
}

fn parse_hms(s: &str) -> Option<(u8, u8, u8)> {
    let mut it = s.split(':');
    let h_s = it.next()?;
    let m_s = it.next()?;
    let s_s = it.next()?;
    if it.next().is_some() || h_s.len() != 2 || m_s.len() != 2 || s_s.len() != 2 {
        return None;
    }
    let h: u8 = h_s.parse().ok()?;
    let m: u8 = m_s.parse().ok()?;
    let sec: u8 = s_s.parse().ok()?;
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some((h, m, sec))
}

/// Converts a validated UTC Gregorian civil date/time (year >= 1970) to [`SystemTime`].
fn utc_to_system_time(
    year: i64,
    month: u8,
    day: u8,
    hour: u8,
    min: u8,
    sec: u8,
) -> Option<SystemTime> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = u64::try_from(y.rem_euclid(400)).ok()?;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_i64 = era * 146_097 + i64::try_from(doe).ok()? - 719_468;
    let days = u64::try_from(days_i64).ok()?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3600 + u64::from(min) * 60 + u64::from(sec))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// Parses an RFC 9110 HTTP-date (IMF-fixdate, RFC 850, or `asctime` format).
fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let parts: Vec<&str> = raw.split_ascii_whitespace().collect();
    match parts.as_slice() {
        // IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
        [dow, day_s, mon_s, year_s, hms_s, tz]
            if (tz.eq_ignore_ascii_case("gmt") || tz.eq_ignore_ascii_case("utc"))
                && dow.ends_with(',')
                && is_short_weekday(&dow[..dow.len() - 1])
                && year_s.len() == 4
                && (1..=2).contains(&day_s.len()) =>
        {
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let year: i64 = year_s.parse().ok()?;
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        // RFC 850: "Sunday, 06-Nov-94 08:49:37 GMT"
        [dow, dmy, hms_s, tz]
            if (tz.eq_ignore_ascii_case("gmt") || tz.eq_ignore_ascii_case("utc"))
                && dow.ends_with(',')
                && is_long_weekday(&dow[..dow.len() - 1]) =>
        {
            let mut it = dmy.split('-');
            let day_s = it.next()?;
            let mon_s = it.next()?;
            let yy_s = it.next()?;
            if it.next().is_some() || yy_s.len() != 2 || !(1..=2).contains(&day_s.len()) {
                return None;
            }
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let yy: i64 = yy_s.parse().ok()?;
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        // ANSI C asctime(): "Sun Nov  6 08:49:37 1994"
        [dow, mon_s, day_s, hms_s, year_s]
            if is_short_weekday(dow) && year_s.len() == 4 && (1..=2).contains(&day_s.len()) =>
        {
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let year: i64 = year_s.parse().ok()?;
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        _ => None,
    }
}

fn clamp_secs_f64(secs: f64) -> Option<Duration> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    if secs == 0.0 {
        return Some(Duration::ZERO);
    }
    let max_secs = MAX_RETRY_AFTER_SECS as f64;
    if secs >= max_secs {
        return Some(Duration::from_secs(MAX_RETRY_AFTER_SECS));
    }
    Some(Duration::from_secs_f64(secs))
}

fn parse_retry_after_ms(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let max_ms = MAX_RETRY_AFTER_SECS.saturating_mul(1000);
        let ms = trimmed.parse::<u64>().unwrap_or(max_ms).min(max_ms);
        return Some(Duration::from_millis(ms));
    }
    let ms = trimmed.parse::<f64>().ok()?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    clamp_secs_f64(ms / 1000.0)
}

fn parse_retry_after_header(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed
            .parse::<u64>()
            .unwrap_or(MAX_RETRY_AFTER_SECS)
            .min(MAX_RETRY_AFTER_SECS);
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        return clamp_secs_f64(secs);
    }
    let target = parse_http_date(trimmed)?;
    let wait = target.duration_since(now).unwrap_or(Duration::ZERO);
    Some(wait.min(Duration::from_secs(MAX_RETRY_AFTER_SECS)))
}

fn duration_to_ceil_secs(d: Duration) -> u64 {
    d.as_secs()
        .saturating_add(u64::from(d.subsec_nanos() > 0))
        .min(MAX_RETRY_AFTER_SECS)
}

fn retry_after_duration_at(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(ms_dur) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_ms)
    {
        return Some(ms_dur);
    }
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_retry_after_header(s, now))
}

fn retry_after_duration(headers: &HeaderMap) -> Option<Duration> {
    retry_after_duration_at(headers, SystemTime::now())
}

fn retry_after_secs_at(headers: &HeaderMap, now: SystemTime) -> Option<u64> {
    retry_after_duration_at(headers, now).map(duration_to_ceil_secs)
}

/// Parses `retry-after-ms` or `Retry-After` (numeric seconds or RFC 9110
/// HTTP-date) into whole seconds (rounded up), clamped to [`MAX_RETRY_AFTER_SECS`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    retry_after_secs_at(headers, SystemTime::now())
}

/// Reads Google's `RetryInfo` wait from an error object:
/// `details[].retryDelay`, a protobuf Duration such as `"37s"` or `"0.5s"`.
/// Gemini sends the wait only here, never in a `Retry-After` header.
fn retry_info_delay(error: &Value) -> Option<Duration> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .find_map(|detail| detail.get("retryDelay")?.as_str())
        .and_then(|raw| raw.trim().strip_suffix('s')?.parse::<f64>().ok())
        .and_then(clamp_secs_f64)
}

/// [`retry_info_delay`] in whole seconds, rounded up.
pub(crate) fn retry_info_secs(error: &Value) -> Option<u64> {
    retry_info_delay(error).map(duration_to_ceil_secs)
}

/// Finds a `RetryInfo` wait in an HTTP error body, which Gemini may wrap in an array.
fn body_retry_delay(body: &str) -> Option<Duration> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    let value = value.get(0).unwrap_or(&value);
    retry_info_delay(value.get("error")?)
}

/// Whether a send failure is worth repeating: the connection timed out, was
/// reset, or closed before any response arrived.
///
/// Failures that would only repeat, such as a refused connection, a bad
/// certificate, a DNS error or an address blocked by policy, are reported at
/// once. So is a total request timeout, which already used its whole budget.
///
/// `retry_connect_timeout` is false for metadata requests, see [`send_request`].
fn is_retryable_transport_error(err: &reqwest::Error, retry_connect_timeout: bool) -> bool {
    if err.is_timeout() {
        return retry_connect_timeout && err.is_connect();
    }
    let mut source = StdError::source(err);
    while let Some(cause) = source {
        if let Some(io_err) = cause.downcast_ref::<io::Error>()
            && matches!(
                io_err.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            )
        {
            return true;
        }
        // hyper reports a clean close before the response head without an
        // `io::Error`, and its error type is not re-exported by reqwest.
        if cause
            .to_string()
            .starts_with("connection closed before message completed")
        {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Whether a server error says that the model cannot read images at all.
fn says_images_unsupported(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let contains = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    contains(&["image", "vision", "multimodal"])
        && contains(&["not supported", "unsupported", "not support"])
}

/// Returns a uniform pseudo-random value in `[0.0, 1.0)` for retry jitter.
fn jitter_unit() -> f64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut z = nanos.wrapping_add(n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

/// Computes bounded exponential backoff with ±25% jitter for `attempt` (0-indexed).
fn retry_backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.min(10);
    let base_ms = INITIAL_RETRY_BACKOFF_MS.saturating_mul(1u64 << shift);
    let max_ms = MAX_AUTO_RETRY_WAIT_SECS.saturating_mul(1000);
    let capped_ms = base_ms.min(max_ms);
    let factor = 0.75 + 0.5 * jitter_unit();
    let jittered_ms = ((capped_ms as f64) * factor).round() as u64;
    Duration::from_millis(jittered_ms.clamp(1, max_ms))
}

/// Takes one retry from the request's budget and returns how long to wait first.
///
/// The provider's own delay is used as given, except that zero counts as no
/// stated delay, so that the retries are not all used up within an instant.
/// Returns `None` when the budget is spent or that delay is longer than
/// [`MAX_AUTO_RETRY_WAIT_SECS`].
fn take_retry(attempts: &mut u32, provider_delay: Option<Duration>) -> Option<Duration> {
    if *attempts >= MAX_TRANSIENT_RETRIES {
        return None;
    }
    let wait = provider_delay
        .filter(|delay| !delay.is_zero())
        .unwrap_or_else(|| retry_backoff_delay(*attempts));
    if wait > Duration::from_secs(MAX_AUTO_RETRY_WAIT_SECS) {
        return None;
    }
    *attempts += 1;
    Some(wait)
}

/// Sleeps for `wait`, returning early with an error if `cancel` fires.
async fn wait_before_retry(
    wait: Duration,
    cancel: &CancellationToken,
) -> Result<(), ProviderError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        () = tokio::time::sleep(wait) => Ok(()),
    }
}

/// Reads at most `limit` bytes of a response body as lossy UTF-8 (best-effort).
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

/// Reads at most `limit` bytes of an error response body as lossy UTF-8,
/// respecting `cancel` and an overall `timeout` deadline so a stalled error
/// response can never hang the request.
async fn read_error_body_capped(
    mut resp: reqwest::Response,
    limit: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, ProviderError> {
    if limit == 0 {
        return if cancel.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            Ok(String::new())
        };
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            res = tokio::time::timeout_at(deadline, resp.chunk()) => match res {
                Ok(Ok(Some(bytes))) => bytes,
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
            },
        };
        let room = limit.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= limit {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a response body strictly up to `limit` bytes.
///
/// Mid-body transport errors propagate as [`ProviderError::Network`] via
/// [`from_reqwest`]. Responses exceeding `limit` fail with an explicit
/// [`ProviderError::Protocol`] size-limit error instead of truncating.
pub(crate) async fn read_body_strict(
    mut resp: reqwest::Response,
    limit: usize,
    ctx: &ReqCtx<'_>,
) -> Result<Vec<u8>, ProviderError> {
    if let Some(len) = resp.content_length()
        && len > limit as u64
    {
        return Err(ProviderError::Protocol(format!(
            "{}: response body exceeds {limit} byte limit",
            ctx.label
        )));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| from_reqwest(e, ctx.label, ctx.secret))?
    {
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(ProviderError::Protocol(format!(
                "{}: response body exceeds {limit} byte limit",
                ctx.label
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Request context used for error labelling and scrubbing.
pub(crate) struct ReqCtx<'a> {
    pub label: &'a str,
    pub secret: Option<&'a SecretKey>,
    pub retry: RetryRule,
}

/// Which failed requests may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryRule {
    /// Any failure that usually clears up on its own.
    Transient,
    /// Only answers which say that the server did not start. For requests where every
    /// attempt is a full charge, such as a picture: the headers arrive when the picture is
    /// done, so a gateway can answer 504 while the server is still drawing it.
    OnlyIfNotStarted,
}

impl RetryRule {
    /// `states_wait` tells whether the answer names a time to wait. A 503 without one can
    /// also come from a gateway that lost a server which was already working.
    fn allows(self, status: u16, states_wait: bool) -> bool {
        match self {
            Self::Transient => is_transient_status(status),
            Self::OnlyIfNotStarted => match status {
                429 | 529 => true,
                503 => states_wait,
                _ => false,
            },
        }
    }
}

/// Sends a request, mapping non-success statuses to scrubbed errors.
///
/// Retries transient HTTP statuses (`429`, `500`, `502`, `503`, `504`, `529`)
/// and connections dropped before a response until `attempts` reaches
/// [`MAX_TRANSIENT_RETRIES`]. Honours `Retry-After` / `retry-after-ms`, or the
/// `RetryInfo` delay in a `429`/`503` body, when at most
/// [`MAX_AUTO_RETRY_WAIT_SECS`], otherwise applies bounded exponential backoff
/// with jitter. Both error-body reads and retry sleeps respect `cancel`.
/// [`ReqCtx::retry`] can narrow this down.
///
/// `attempts` counts retries already used. Callers that send the same request
/// more than once pass the same counter so the limit covers all of them.
///
/// `header_timeout` bounds each attempt from the start of the send until the
/// response headers arrive, and expiry is not retried. Streaming clients have
/// no total timeout, so callers must pass `Some` for them: a server that
/// accepts the connection and never answers would otherwise hang the turn.
/// `None` is for metadata requests (model lists, health checks, embeddings),
/// whose clients already carry a total timeout. Their connect timeouts are not
/// retried either: they often delay something else, and Ollama tries two URLs.
pub(crate) async fn send_request<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
    attempts: &mut u32,
    header_timeout: Option<Duration>,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    send_request_inner(make, ctx, cancel, attempts, header_timeout, false).await
}

/// Like [`send_request`], but returns a 3xx response instead of an error so the
/// caller can validate its `Location` before following it. Requests must carry a
/// total timeout.
pub(crate) async fn send_request_no_redirect_error<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    send_request_inner(make, ctx, cancel, &mut 0, None, true).await
}

async fn send_request_inner<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
    attempts: &mut u32,
    header_timeout: Option<Duration>,
    accept_redirects: bool,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    loop {
        let send = make().send();
        let fut = async {
            match header_timeout {
                Some(limit) => tokio::time::timeout(limit, send).await.map_err(|_| {
                    ProviderError::Network(format!(
                        "{}: no response headers within {}s. If the server needs longer, raise \
                         \"Wait for a model server to respond\" in Settings → General.",
                        ctx.label,
                        limit.as_secs()
                    ))
                }),
                None => Ok(send.await),
            }
        };
        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            result = fut => match result? {
                Ok(resp) => resp,
                Err(HttpSendError::Preflight(err)) => {
                    return Err(ProviderError::Network(format!("{}: {err}", ctx.label)));
                }
                Err(HttpSendError::Transport(err)) => {
                    // A lost connection does not tell whether the server started.
                    let retry = (ctx.retry == RetryRule::Transient
                        && is_retryable_transport_error(&err, header_timeout.is_some()))
                        .then(|| take_retry(attempts, None))
                        .flatten();
                    let err = from_reqwest(err, ctx.label, ctx.secret);
                    let Some(wait) = retry else {
                        return Err(err);
                    };
                    tracing::debug!(
                        provider = ctx.label,
                        error = %err,
                        attempt = *attempts,
                        wait_ms = wait.as_millis(),
                        "retrying request after a dropped connection"
                    );
                    wait_before_retry(wait, cancel).await?;
                    continue;
                }
            },
        };
        let status = resp.status();
        if status.is_success() || (accept_redirects && status.is_redirection()) {
            return Ok(resp);
        }
        let status_code = status.as_u16();
        let mut retry_after = retry_after_duration(resp.headers());
        let mut unread = Some(resp);
        let mut body = String::new();
        // Gemini states its wait in the body of these two statuses. llama.cpp answers images
        // that the model cannot read with 500, and asking again gives the same answer. Other
        // errors are retried without waiting for a body that may be slow to arrive.
        let may_state_wait = retry_after.is_none() && matches!(status_code, 429 | 503);
        if (may_state_wait || status_code == 500)
            && let Some(resp) = unread.take()
        {
            body = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES, ERROR_BODY_TIMEOUT, cancel)
                .await?;
            if may_state_wait {
                retry_after = body_retry_delay(&body);
            }
        }

        if ctx.retry.allows(status_code, retry_after.is_some())
            && !(status_code == 500 && says_images_unsupported(&body))
            && let Some(wait) = take_retry(attempts, retry_after)
        {
            drop(unread);
            tracing::debug!(
                provider = ctx.label,
                status = status_code,
                attempt = *attempts,
                wait_ms = wait.as_millis(),
                "retrying transient HTTP error"
            );
            wait_before_retry(wait, cancel).await?;
            continue;
        }

        if let Some(resp) = unread {
            body = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES, ERROR_BODY_TIMEOUT, cancel)
                .await?;
        }
        return Err(status_error(
            ctx.label,
            status_code,
            &body,
            retry_after.map(duration_to_ceil_secs),
            ctx.secret,
        ));
    }
}

/// Performs a GET and strictly reads and parses a capped JSON body, with status
/// mapping and network-error propagation.
pub(crate) async fn get_json<F>(
    make: F,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    let cancel = CancellationToken::new();
    let resp = send_request(make, ctx, &cancel, &mut 0, None).await?;
    parse_json_body(resp, ctx).await
}

/// Like [`get_json`], for requests that cost money each time they run: sends the request again
/// only after an answer which says that it was not carried out.
pub(crate) async fn get_json_billed<F>(
    make: F,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    let cancel = CancellationToken::new();
    let resp =
        send_request_with_retries(make, ctx, &cancel, &mut 0, None, RetryRule::NotCarriedOut)
            .await?;
    parse_json_body(resp, ctx).await
}

async fn parse_json_body(
    resp: reqwest::Response,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError> {
    let body = read_body_strict(resp, MAX_JSON_BODY_BYTES, ctx).await?;
    serde_json::from_slice(&body).map_err(|e| {
        ProviderError::Protocol(format!(
            "{}: invalid JSON in response ({})",
            ctx.label,
            redact(&e.to_string(), ctx.secret)
        ))
    })
}

/// No form of a [`FallbackUrl`] is known to work yet.
const FORM_UNKNOWN: u8 = 0;
/// The preferred form answered.
const FORM_PREFERRED: u8 = 1;
/// Only the form the user typed answered.
const FORM_AS_TYPED: u8 = 2;

/// A URL that Shale completed (for example with `/v1`), plus the form the user
/// typed for servers that do not use the completed one.
///
/// Requests go to the preferred form first. Only if that answers 404 is the
/// typed form tried, once. The form that worked is remembered, so later requests
/// go straight to it. A 404 carries no part of an answer, and both forms must
/// come from the same validated base URL, so the second request cannot repeat
/// output or send the key to another host.
#[derive(Debug, Clone)]
pub(crate) struct FallbackUrl {
    preferred: String,
    as_typed: Option<String>,
    answered: Arc<AtomicU8>,
}

impl FallbackUrl {
    pub(crate) fn new(preferred: String, as_typed: &str) -> Self {
        let as_typed = as_typed.trim_end_matches('/');
        Self {
            as_typed: (as_typed != preferred).then(|| as_typed.to_owned()),
            preferred,
            answered: Arc::new(AtomicU8::new(FORM_UNKNOWN)),
        }
    }

    /// The same two forms with their own memory. A gateway can serve one
    /// endpoint with a version and another without, so chat and the model list
    /// must not decide for each other.
    pub(crate) fn for_other_endpoint(&self) -> Self {
        Self {
            preferred: self.preferred.clone(),
            as_typed: self.as_typed.clone(),
            answered: Arc::new(AtomicU8::new(FORM_UNKNOWN)),
        }
    }

    /// The form that requests currently go to first.
    pub(crate) fn current(&self) -> &str {
        match &self.as_typed {
            Some(typed) if self.answered.load(Ordering::Relaxed) == FORM_AS_TYPED => typed,
            _ => &self.preferred,
        }
    }

    /// Like [`send_request`]; `make` builds the request for the given form.
    pub(crate) async fn send_request<F>(
        &self,
        make: F,
        ctx: &ReqCtx<'_>,
        cancel: &CancellationToken,
        attempts: &mut u32,
        header_timeout: Option<Duration>,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: Fn(&str) -> HardenedRequest,
    {
        let Some(as_typed) = &self.as_typed else {
            return send_request(
                || make(&self.preferred),
                ctx,
                cancel,
                attempts,
                header_timeout,
            )
            .await;
        };
        let known_form = self.answered.load(Ordering::Relaxed);
        let first = if known_form == FORM_AS_TYPED {
            as_typed
        } else {
            &self.preferred
        };
        let not_found =
            match send_request(|| make(first), ctx, cancel, attempts, header_timeout).await {
                Ok(resp) => {
                    if known_form == FORM_UNKNOWN {
                        self.answered.store(FORM_PREFERRED, Ordering::Relaxed);
                    }
                    return Ok(resp);
                }
                Err(err) if !is_route_missing(&err, &[404]) => return Err(err),
                Err(err) => err,
            };
        if known_form != FORM_UNKNOWN {
            // Usually an unknown model. The server may also have been replaced,
            // so let the next request find the right form again.
            self.answered.store(FORM_UNKNOWN, Ordering::Relaxed);
            return Err(not_found);
        }

        tracing::debug!(
            provider = ctx.label,
            "completed base URL answered 404; trying the base URL as typed"
        );
        match send_request(|| make(as_typed), ctx, cancel, attempts, header_timeout).await {
            // A web app that serves its page for every path is not the API.
            Ok(resp) if is_html(&resp) => Err(not_found),
            Ok(resp) => {
                self.answered.store(FORM_AS_TYPED, Ordering::Relaxed);
                Ok(resp)
            }
            // Neither form exists, so report the one that was expected to.
            Err(err) if is_route_missing(&err, &[404, 405]) => Err(not_found),
            // The typed form exists and explains what is wrong. Callers also
            // need its 400 errors to drop parameters that the server rejects.
            Err(err) => Err(err),
        }
    }

    /// Like [`get_json`]; `make` builds the request for the given form.
    pub(crate) async fn get_json<F>(
        &self,
        make: F,
        ctx: &ReqCtx<'_>,
    ) -> Result<serde_json::Value, ProviderError>
    where
        F: Fn(&str) -> HardenedRequest,
    {
        let resp = self
            .send_request(make, ctx, &CancellationToken::new(), &mut 0, None)
            .await?;
        parse_json_body(resp, ctx).await
    }
}

fn is_route_missing(err: &ProviderError, statuses: &[u16]) -> bool {
    matches!(err, ProviderError::Http { status, .. } if statuses.contains(status))
}

fn is_html(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().to_ascii_lowercase().starts_with("text/html"))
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

/// How long a stream yields nothing before [`StreamPart::Progress`] is passed on.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

/// Control flow returned by an [`SseDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    Done,
}

/// Provider-specific translation of SSE events into [`StreamPart`]s.
pub(crate) trait SseDecoder: Send + 'static {
    /// Added to "Check the base URL" when the server did not answer with a
    /// stream. Empty for providers whose API version Shale adds by itself.
    const BASE_URL_HINT: &'static str = "";

    /// Turns a chunk of the body into SSE framing, for servers that stream in another format.
    fn frame(&mut self, chunk: Bytes) -> Bytes {
        chunk
    }

    /// Handles one SSE event. Returning `Flow::Done` ends the stream (the
    /// decoder must have emitted its final parts).
    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<Flow, ProviderError>;

    /// Called once at EOF if the decoder never returned `Flow::Done`.
    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError>;

    /// Whether the model has produced anything: text, reasoning, any part of a
    /// tool call, or billed output tokens. This must include output the decoder
    /// is still buffering or does not display, because a stream that fails
    /// after this point is never sent again.
    fn saw_output(&self) -> bool;

    /// Called once when the stream fails or is cancelled before the decoder
    /// finished, so that content it was still holding back is delivered ahead of
    /// the error.
    fn on_abort(&mut self, _out: &mut VecDeque<StreamPart>) {}
}

/// Whether a body starts like an HTML or XML page. No event stream does. The
/// `Content-Type` is no proof, because small relays label streams `text/html`.
fn starts_with_markup(body: &[u8]) -> bool {
    let body = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
    body.trim_ascii_start().starts_with(b"<")
}

/// A streaming request that can be sent again unchanged.
pub(crate) struct StreamRequest {
    pub client: HardenedClient,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Value,
    pub label: &'static str,
    pub secret: Option<SecretKey>,
    /// Retries already used from [`MAX_TRANSIENT_RETRIES`].
    pub attempts: u32,
    pub retry: RetryRule,
    /// Largest accepted event of the stream.
    pub max_event_bytes: usize,
    /// Response-header deadline, applied afresh to every attempt.
    pub header_timeout: Duration,
}

impl StreamRequest {
    async fn resend(
        &mut self,
        wait: Duration,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, ProviderError> {
        wait_before_retry(wait, cancel).await?;
        let ctx = ReqCtx {
            label: self.label,
            secret: self.secret.as_ref(),
            retry: self.retry,
        };
        send_request(
            || {
                self.client
                    .post(&self.url)
                    .headers(self.headers.clone())
                    .json(&self.body)
            },
            &ctx,
            cancel,
            &mut self.attempts,
            Some(self.header_timeout),
        )
        .await
    }
}

struct DriveState<D> {
    request: StreamRequest,
    new_decoder: Box<dyn Fn() -> D + Send>,
    bytes: ByteStream,
    /// Media type of the response, lowercase and without parameters.
    media_type: Option<String>,
    /// Body received so far, kept only until the first SSE event arrives.
    undecoded: Vec<u8>,
    saw_event: bool,
    /// Cleared once a part has been passed on, because a repeat could duplicate it.
    replayable: bool,
    /// Set when the server itself reported the failure in its response. Any
    /// other failure after the headers (a lost connection, silence, an early
    /// end) leaves open whether the model ran, so a repeat could be billed twice.
    server_reported: bool,
    parser: SseParser,
    decoder: D,
    cancel: CancellationToken,
    idle: Duration,
    queue: VecDeque<StreamPart>,
    pending_err: Option<ProviderError>,
    done: bool,
    events: Vec<SseEvent>,
    last_part_at: Instant,
}

enum Step {
    Cancelled,
    IdleTimeout,
    Chunk(Option<Result<Bytes, ProviderError>>),
}

/// The parts of a response that the stream driver reads.
pub(crate) struct ResponseBody {
    pub bytes: ByteStream,
    /// Media type of the response, lowercase and without parameters.
    pub media_type: Option<String>,
}

impl ResponseBody {
    fn from_response(resp: reqwest::Response, request: &StreamRequest) -> Self {
        let media_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty());
        Self {
            bytes: byte_stream(resp, request.label, request.secret.clone()),
            media_type,
        }
    }
}

impl<D: SseDecoder> DriveState<D> {
    fn new(
        body: ResponseBody,
        request: StreamRequest,
        new_decoder: Box<dyn Fn() -> D + Send>,
        cancel: CancellationToken,
        idle: Duration,
    ) -> Self {
        let parser = SseParser::with_max_event_bytes(request.max_event_bytes);
        Self {
            bytes: body.bytes,
            media_type: body.media_type,
            decoder: new_decoder(),
            done: false,
            pending_err: None,
            request,
            new_decoder,
            undecoded: Vec::new(),
            saw_event: false,
            replayable: true,
            server_reported: false,
            parser,
            cancel,
            idle,
            queue: VecDeque::new(),
            events: Vec::new(),
            last_part_at: Instant::now(),
        }
    }

    /// Takes a retry for `err` if sending the request again is safe: the server
    /// reported a transient error itself, and nothing the model produced has
    /// arrived yet.
    fn take_replay(&mut self, err: &ProviderError) -> Option<Duration> {
        // A stream that has started may already be billed in full.
        if self.request.retry == RetryRule::OnlyIfNotStarted
            || !self.server_reported
            || !self.replayable
            || self.decoder.saw_output()
            || !err.is_transient()
        {
            return None;
        }
        let provider_delay = err.retry_after_secs().map(Duration::from_secs);
        take_retry(&mut self.request.attempts, provider_delay)
    }

    /// Tells the user why a response that broke off without any output was not
    /// requested again.
    fn explain_no_replay(&self, err: ProviderError) -> ProviderError {
        if !self.replayable || self.decoder.saw_output() {
            return err;
        }
        let explain = |msg: String| {
            format!(
                "{msg}. No reply had arrived yet. Shale did not send the request again, because \
                 the provider may already have billed it"
            )
        };
        match err {
            ProviderError::Network(msg) => ProviderError::Network(explain(msg)),
            ProviderError::Truncated(msg) => ProviderError::Truncated(explain(msg)),
            other => other,
        }
    }

    fn html_page_error(&self) -> ProviderError {
        ProviderError::InvalidConfig(format!(
            "{}: base URL returned an HTML page, not an API stream. Check the base URL{}",
            self.request.label,
            D::BASE_URL_HINT
        ))
    }

    /// Explains a `200` body that ended without a single SSE event, or returns
    /// `None` if it looks like an event stream that was cut off.
    fn non_stream_error(&mut self) -> Option<ProviderError> {
        let label = self.request.label;
        let body = String::from_utf8_lossy(&self.undecoded).into_owned();
        let text = body.trim();
        match serde_json::from_str::<Value>(text) {
            Ok(value @ (Value::Object(_) | Value::Array(_))) => {
                Some(self.json_body_error(text, &value))
            }
            _ => self
                .media_type
                .as_deref()
                .filter(|media_type| *media_type != "text/event-stream")
                .map(|media_type| {
                    ProviderError::InvalidConfig(format!(
                        "{label}: base URL returned {}, not an API stream. Check the base URL{}",
                        truncate_message(&redact(media_type, self.request.secret.as_ref())),
                        D::BASE_URL_HINT
                    ))
                }),
        }
    }

    fn json_body_error(&mut self, text: &str, value: &Value) -> ProviderError {
        let label = self.request.label;
        // Gemini wraps error bodies in a one-element array.
        let object = value.get(0).unwrap_or(value);
        if object.get("error").is_some_and(|e| !e.is_null()) {
            // The decoder already knows how this provider encodes auth, rate
            // limit and overload errors, so let it classify the body. It reports
            // shapes it does not know as protocol errors, which are less
            // specific than the message extracted below.
            let event = SseEvent {
                event: None,
                data: object.to_string(),
                id: None,
            };
            if let Err(err) = self.decoder.on_event(event, &mut VecDeque::new())
                && !matches!(err, ProviderError::Protocol(_))
            {
                self.server_reported = true;
                return err;
            }
        } else if ["choices", "content", "candidates"]
            .iter()
            .any(|key| object.get(key).is_some())
        {
            return ProviderError::InvalidConfig(format!(
                "{label}: server ignored streaming and returned a complete JSON response. Shale \
                 needs an endpoint that supports streaming"
            ));
        }
        match extract_error_message(text) {
            Some(msg) => ProviderError::Protocol(format!(
                "{label}: {}",
                truncate_message(&redact(&msg, self.request.secret.as_ref()))
            )),
            None => ProviderError::InvalidConfig(format!(
                "{label}: base URL returned JSON, not an API stream. Check the base URL{}",
                D::BASE_URL_HINT
            )),
        }
    }

    /// Takes the next part to yield, leaving out [`StreamPart::Progress`] unless nothing else
    /// was yielded for [`PROGRESS_INTERVAL`].
    fn next_part(&mut self, now: Instant) -> Option<StreamPart> {
        while let Some(part) = self.queue.pop_front() {
            let is_news = !matches!(part, StreamPart::Progress)
                || now.saturating_duration_since(self.last_part_at) >= PROGRESS_INTERVAL;
            if is_news {
                self.last_part_at = now;
                return Some(part);
            }
        }
        None
    }

    /// Ends the stream with `err` after releasing content held by the decoder.
    fn abort(&mut self, err: ProviderError) {
        self.decoder.on_abort(&mut self.queue);
        self.pending_err = Some(err);
        self.done = true;
    }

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
                    self.server_reported = true;
                    self.abort(e);
                    return;
                }
            }
        }
    }

    fn handle_eof(&mut self) {
        match self.parser.finish() {
            Ok(Some(ev)) => {
                self.saw_event = true;
                self.events.push(ev);
                self.handle_events();
                if self.done {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                self.abort(e);
                return;
            }
        }
        if !self.saw_event
            && let Some(err) = self.non_stream_error()
        {
            self.pending_err = Some(err);
            self.done = true;
            return;
        }
        if let Err(e) = self.decoder.on_eof(&mut self.queue) {
            self.pending_err = Some(self.explain_no_replay(e));
        }
        self.done = true;
    }
}

/// Drives an SSE response through a decoder, yielding [`StreamPart`]s.
///
/// Ends after the decoder signals completion, at EOF, on the first error, on
/// cancellation (yielding [`ProviderError::Cancelled`]), or after `idle`
/// without bytes. Dropping the returned stream closes the connection.
///
/// A transient error that the server reports before any model output is not
/// yielded: `request` is sent again with a fresh decoder, within its retry
/// budget. A lost connection, silence or an early end is always yielded, because
/// the model may have run and been billed without anything reaching Shale.
pub(crate) fn drive_sse<D: SseDecoder>(
    resp: reqwest::Response,
    request: StreamRequest,
    new_decoder: impl Fn() -> D + Send + 'static,
    cancel: CancellationToken,
    idle: Duration,
) -> PartStream {
    let body = ResponseBody::from_response(resp, &request);
    drive_body(body, request, new_decoder, cancel, idle)
}

/// Like [`drive_sse`], for a response whose body is already a byte stream.
pub(crate) fn drive_body<D: SseDecoder>(
    body: ResponseBody,
    request: StreamRequest,
    new_decoder: impl Fn() -> D + Send + 'static,
    cancel: CancellationToken,
    idle: Duration,
) -> PartStream {
    let state = DriveState::new(body, request, Box::new(new_decoder), cancel, idle);
    Box::pin(futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(part) = st.next_part(Instant::now()) {
                if st.replayable {
                    st.replayable = false;
                    // It can hold megabytes of attachments and is not needed again.
                    st.request.body = Value::Null;
                }
                return Some((Ok(part), st));
            }
            if let Some(err) = st.pending_err.take() {
                st.done = true;
                let Some(wait) = st.take_replay(&err) else {
                    return Some((Err(err), st));
                };
                tracing::debug!(
                    provider = st.request.label,
                    error = %err,
                    attempt = st.request.attempts,
                    wait_ms = wait.as_millis(),
                    "retrying stream after the server reported an error before any output"
                );
                // Close the failed response before waiting.
                st.bytes = Box::pin(futures::stream::empty());
                match st.request.resend(wait, &st.cancel).await {
                    Ok(resp) => {
                        let body = ResponseBody::from_response(resp, &st.request);
                        st = DriveState::new(body, st.request, st.new_decoder, st.cancel, st.idle);
                        continue;
                    }
                    Err(err) => return Some((Err(err), st)),
                }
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
                Step::Cancelled => st.abort(ProviderError::Cancelled),
                Step::IdleTimeout => {
                    let err = ProviderError::Network(format!(
                        "{}: no data received for {}s",
                        st.request.label,
                        st.idle.as_secs()
                    ));
                    let err = st.explain_no_replay(err);
                    st.abort(err);
                }
                Step::Chunk(Some(Ok(bytes))) => {
                    if !st.saw_event {
                        let room = MAX_UNDECODED_BODY_BYTES.saturating_sub(st.undecoded.len());
                        st.undecoded
                            .extend_from_slice(&bytes[..bytes.len().min(room)]);
                        if starts_with_markup(&st.undecoded) {
                            st.pending_err = Some(st.html_page_error());
                            st.done = true;
                            continue;
                        }
                    }
                    // After the check above, which has to see the body as the server sent it.
                    let bytes = st.decoder.frame(bytes);
                    let mut events = std::mem::take(&mut st.events);
                    match st.parser.push_into(&bytes, &mut events) {
                        Ok(()) => {
                            if !st.saw_event && !events.is_empty() {
                                st.saw_event = true;
                                st.undecoded = Vec::new();
                            }
                            st.events = events;
                            st.handle_events();
                        }
                        Err(e) => st.abort(e),
                    }
                }
                Step::Chunk(Some(Err(e))) => {
                    let err = st.explain_no_replay(e);
                    st.abort(err);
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

/// Whether a URL path segment names an API version (`v1`, `v1beta`, `v0`, ...).
pub(crate) fn is_api_version_segment(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    rest.starts_with(|c: char| c.is_ascii_digit())
        && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
}

/// Appends `version` to a validated `base` whose path does not already end in
/// an API version segment, so `https://host` and `https://host/anthropic` work
/// like `https://host/v1` and `https://host/anthropic/v1`.
///
/// Only the last segment counts: gateways may carry their own version earlier
/// in the path (`https://gateway.example/v1/<account>/anthropic`).
pub(crate) fn with_api_version(base: &str, version: &str) -> String {
    let base = base.trim_end_matches('/');
    let is_versioned = Url::parse(base).is_ok_and(|url| {
        url.path_segments()
            .and_then(|mut segments| segments.next_back())
            .is_some_and(is_api_version_segment)
    });
    if is_versioned {
        base.to_owned()
    } else {
        join_url(base, version)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use reqwest::dns::{Addrs, Name, Resolving};

    use super::*;

    struct NoDecoder;

    impl SseDecoder for NoDecoder {
        fn on_event(
            &mut self,
            _event: SseEvent,
            _out: &mut VecDeque<StreamPart>,
        ) -> Result<Flow, ProviderError> {
            Ok(Flow::Continue)
        }

        fn on_eof(&mut self, _out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError> {
            Ok(())
        }

        fn saw_output(&self) -> bool {
            false
        }
    }

    #[test]
    fn progress_is_passed_on_only_after_a_quiet_time() {
        let start = Instant::now();
        let mut state = DriveState {
            request: StreamRequest {
                client: shared_loopback_discovery_client().unwrap().clone(),
                url: String::new(),
                headers: HeaderMap::new(),
                body: Value::Null,
                label: "test",
                secret: None,
                attempts: 0,
                header_timeout: Duration::from_secs(60),
            },
            new_decoder: Box::new(|| NoDecoder),
            bytes: Box::pin(futures::stream::empty()),
            media_type: None,
            undecoded: Vec::new(),
            saw_event: false,
            replayable: true,
            server_reported: false,
            parser: SseParser::new(),
            decoder: NoDecoder,
            cancel: CancellationToken::new(),
            idle: Duration::from_secs(60),
            queue: VecDeque::new(),
            pending_err: None,
            done: false,
            events: Vec::new(),
            last_part_at: start,
        };
        let mut parts_at = |seconds: u64, parts: &[StreamPart]| {
            state.queue.extend(parts.iter().cloned());
            let now = start + Duration::from_secs(seconds);
            std::iter::from_fn(|| state.next_part(now)).collect::<Vec<_>>()
        };
        let text = StreamPart::Text("a".into());
        assert_eq!(parts_at(1, &[StreamPart::Progress]), []);
        assert_eq!(parts_at(20, &[StreamPart::Progress, text.clone()]), [text]);
        assert_eq!(parts_at(45, &[StreamPart::Progress]), []);
        assert_eq!(
            parts_at(50, &[StreamPart::Progress, StreamPart::Progress]),
            [StreamPart::Progress]
        );
    }

    #[test]
    fn api_version_is_appended_only_when_the_last_segment_lacks_one() {
        for (base, expected) in [
            ("https://api.anthropic.com", "https://api.anthropic.com/v1"),
            ("https://api.anthropic.com/", "https://api.anthropic.com/v1"),
            (
                "https://api.anthropic.com/v1",
                "https://api.anthropic.com/v1",
            ),
            (
                "https://api.anthropic.com/v1/",
                "https://api.anthropic.com/v1",
            ),
            (
                "https://gw.example.com/anthropic",
                "https://gw.example.com/anthropic/v1",
            ),
            (
                "https://gw.example.com/v1/account/anthropic",
                "https://gw.example.com/v1/account/anthropic/v1",
            ),
            // A host or path that merely resembles a version is not one.
            ("https://v1", "https://v1/v1"),
            (
                "https://gw.example.com/vertex",
                "https://gw.example.com/vertex/v1",
            ),
            (
                "https://gw.example.com/v1beta",
                "https://gw.example.com/v1beta",
            ),
        ] {
            assert_eq!(with_api_version(base, "v1"), expected, "base {base}");
        }
    }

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

    fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(k, v) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        map
    }

    #[test]
    fn retry_after_parses_numeric_seconds_and_clamps_huge_floats() {
        let now = utc_to_system_time(2026, 12, 13, 10, 40, 0).unwrap();

        assert_eq!(retry_after_secs(&HeaderMap::new()), None);
        assert_eq!(
            retry_after_secs(&headers_with(&[("retry-after", "0")])),
            Some(0)
        );
        assert_eq!(
            retry_after_secs(&headers_with(&[("retry-after", " 5 ")])),
            Some(5)
        );
        assert_eq!(
            retry_after_secs(&headers_with(&[("retry-after", "0.1")])),
            Some(1)
        );
        assert_eq!(
            retry_after_secs(&headers_with(&[("retry-after", "1.5")])),
            Some(2)
        );
        assert_eq!(
            retry_after_secs(&headers_with(&[("retry-after", "0.0")])),
            Some(0)
        );

        // Huge floats and integer overflows clamp cleanly to MAX_RETRY_AFTER_SECS, never u64::MAX.
        assert_eq!(
            retry_after_secs(&headers_with(&[("retry-after", "1e300")])),
            Some(MAX_RETRY_AFTER_SECS)
        );
        assert_eq!(
            retry_after_secs(&headers_with(&[(
                "retry-after",
                "9999999999999999999999999"
            )])),
            Some(MAX_RETRY_AFTER_SECS)
        );
        assert_eq!(
            retry_after_secs_at(&headers_with(&[("retry-after", "1e20")]), now),
            Some(MAX_RETRY_AFTER_SECS)
        );

        // Negative, NaN, infinite, empty, or garbage values are rejected.
        for bad in ["-1", "-0", "NaN", "inf", "-inf", "", "   ", "not-a-date"] {
            assert_eq!(
                retry_after_secs_at(&headers_with(&[("retry-after", bad)]), now),
                None,
                "expected None for `{bad}`"
            );
        }
    }

    #[test]
    fn retry_after_parses_milliseconds_and_prefers_ms_precision() {
        let now = utc_to_system_time(2026, 12, 13, 10, 40, 0).unwrap();

        let h_zero = headers_with(&[("retry-after-ms", "0")]);
        assert_eq!(retry_after_secs_at(&h_zero, now), Some(0));
        assert_eq!(retry_after_duration_at(&h_zero, now), Some(Duration::ZERO));

        let h_subsec = headers_with(&[("retry-after-ms", "250")]);
        assert_eq!(retry_after_secs_at(&h_subsec, now), Some(1));
        assert_eq!(
            retry_after_duration_at(&h_subsec, now),
            Some(Duration::from_millis(250))
        );

        let h_exact = headers_with(&[("retry-after-ms", "2000")]);
        assert_eq!(retry_after_secs_at(&h_exact, now), Some(2));
        assert_eq!(
            retry_after_duration_at(&h_exact, now),
            Some(Duration::from_secs(2))
        );

        let h_huge = headers_with(&[("retry-after-ms", "1e300")]);
        assert_eq!(
            retry_after_secs_at(&h_huge, now),
            Some(MAX_RETRY_AFTER_SECS)
        );

        // When both headers are present, valid retry-after-ms provides sub-second precision.
        let h_both = headers_with(&[("retry-after", "1"), ("retry-after-ms", "125")]);
        assert_eq!(
            retry_after_duration_at(&h_both, now),
            Some(Duration::from_millis(125))
        );

        // Invalid retry-after-ms falls back cleanly to Retry-After.
        let h_fallback = headers_with(&[("retry-after", "4"), ("retry-after-ms", "bogus")]);
        assert_eq!(retry_after_secs_at(&h_fallback, now), Some(4));
    }

    #[test]
    fn retry_after_parses_rfc9110_http_dates() {
        let now = utc_to_system_time(2026, 12, 13, 10, 40, 0).unwrap();

        // IMF-fixdate (future, exact, past, far-future clamped).
        assert_eq!(
            retry_after_secs_at(
                &headers_with(&[("retry-after", "Sun, 13 Dec 2026 10:40:07 GMT")]),
                now
            ),
            Some(7)
        );
        assert_eq!(
            retry_after_secs_at(
                &headers_with(&[("retry-after", "Sun, 13 Dec 2026 10:40:00 GMT")]),
                now
            ),
            Some(0)
        );
        assert_eq!(
            retry_after_secs_at(
                &headers_with(&[("retry-after", "Sun, 13 Dec 2026 10:35:00 GMT")]),
                now
            ),
            Some(0)
        );
        assert_eq!(
            retry_after_secs_at(
                &headers_with(&[("retry-after", "Sun, 13 Dec 2099 10:40:00 GMT")]),
                now
            ),
            Some(MAX_RETRY_AFTER_SECS)
        );

        // RFC 850 obsolete format.
        assert_eq!(
            retry_after_secs_at(
                &headers_with(&[("retry-after", "Sunday, 13-Dec-26 10:40:12 GMT")]),
                now
            ),
            Some(12)
        );

        // ANSI C asctime() format.
        assert_eq!(
            retry_after_secs_at(
                &headers_with(&[("retry-after", "Sun Dec 13 10:40:19 2026")]),
                now
            ),
            Some(19)
        );

        // Leap year validation.
        assert!(parse_http_date("Thu, 29 Feb 2024 00:00:00 GMT").is_some());
        assert!(parse_http_date("Sun, 29 Feb 2026 00:00:00 GMT").is_none());
    }

    #[test]
    fn retry_backoff_is_bounded_and_jittered() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let d0 = retry_backoff_delay(0);
            assert!(d0 >= Duration::from_millis(187) && d0 <= Duration::from_millis(313));
            seen.insert(d0.as_millis());
        }
        assert!(seen.len() > 1, "expected jittered delays to vary");

        let d1 = retry_backoff_delay(1);
        assert!(d1 >= Duration::from_millis(375) && d1 <= Duration::from_millis(625));

        let d2 = retry_backoff_delay(2);
        assert!(d2 >= Duration::from_millis(750) && d2 <= Duration::from_millis(1250));

        let d_high = retry_backoff_delay(20);
        assert!(d_high <= Duration::from_secs(MAX_AUTO_RETRY_WAIT_SECS));
    }

    #[tokio::test]
    async fn read_error_body_capped_enforces_timeout_and_cancel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 512];
                    let _ = sock.read(&mut req_buf).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 1000\r\n\r\npartial-err",
                        )
                        .await;
                    let _ = sock.flush().await;
                    // Hold connection open so the client blocks waiting for the rest of the body.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });

        let client = build_client(true, None, CONNECT_TIMEOUT, DnsPolicy::LoopbackOnly).unwrap();
        let url = format!("http://{addr}/");

        // 1. Bounded timeout returns partial body instead of hanging.
        let resp = client.get(&url).send().await.unwrap();
        let t0 = tokio::time::Instant::now();
        let body = read_error_body_capped(
            resp,
            MAX_ERROR_BODY_BYTES,
            Duration::from_millis(80),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(body, "partial-err");
        assert!(t0.elapsed() < Duration::from_millis(500));

        // 2. Cancellation token aborts immediately with ProviderError::Cancelled.
        let resp2 = client.get(&url).send().await.unwrap();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel_trigger.cancel();
        });
        let t1 = tokio::time::Instant::now();
        let err = read_error_body_capped(
            resp2,
            MAX_ERROR_BODY_BYTES,
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .expect_err("cancellation must abort stalled error body");
        assert_eq!(err, ProviderError::Cancelled);
        assert!(t1.elapsed() < Duration::from_millis(500));

        srv.abort();
    }

    #[tokio::test]
    async fn read_body_strict_rejects_oversized_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // 1. Oversized Content-Length header.
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
                    .await;
                let _ = sock.write_all(&vec![b'x'; 1024]).await;
            }
            // 2. Oversized chunked transfer encoding (no Content-Length header).
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await;
                let _ = sock
                    .write_all(b"40\r\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\r\n0\r\n\r\n")
                    .await;
            }
        });

        let client = build_client(
            true,
            Some(METADATA_TIMEOUT),
            CONNECT_TIMEOUT,
            DnsPolicy::LoopbackOnly,
        )
        .unwrap();
        let url = format!("http://{addr}/");
        let ctx = ReqCtx {
            label: "TestProvider",
            secret: None,
            retry: RetryRule::Transient,
        };

        let resp1 = client.get(&url).send().await.unwrap();
        let err1 = read_body_strict(resp1, 32, &ctx)
            .await
            .expect_err("oversized Content-Length must fail");
        assert!(
            matches!(err1, ProviderError::Protocol(ref m) if m.contains("exceeds 32 byte limit")),
            "got {err1:?}"
        );

        let resp2 = client.get(&url).send().await.unwrap();
        let err2 = read_body_strict(resp2, 32, &ctx)
            .await
            .expect_err("oversized chunked body must fail");
        assert!(
            matches!(err2, ProviderError::Protocol(ref m) if m.contains("exceeds 32 byte limit")),
            "got {err2:?}"
        );

        srv.abort();
    }

    struct FixedResolver {
        addrs: Vec<SocketAddr>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Resolve for FixedResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let addrs = self.addrs.clone();
            Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
        }
    }

    #[tokio::test]
    async fn system_snapshot_preflights_proxied_targets_and_direct_does_not() {
        use std::sync::atomic::Ordering;

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver = Arc::new(FixedResolver {
            addrs: vec![SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)),
                0,
            )],
            calls: Arc::clone(&calls),
        });
        let snapshot =
            shale_net::SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
        let client = build_hardened_client(
            ProxyMode::System(snapshot),
            Some(Duration::from_secs(1)),
            Duration::from_secs(1),
            DnsPolicy::PublicOnly,
            Some(resolver),
        )
        .expect("client");
        let url = Url::parse("https://rebind.example.com/v1").expect("url");
        let err = client.preflight(&url).await.expect_err("metadata IP");
        assert!(
            err.to_string().contains("blocked by SSRF policy"),
            "unexpected preflight error: {err}"
        );
        assert!(calls.load(Ordering::SeqCst) >= 1);

        let quiet = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let direct = build_hardened_client(
            ProxyMode::direct(),
            Some(Duration::from_secs(1)),
            Duration::from_secs(1),
            DnsPolicy::PublicOnly,
            Some(Arc::new(FixedResolver {
                addrs: vec![SocketAddr::new(
                    IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    0,
                )],
                calls: Arc::clone(&quiet),
            })),
        )
        .expect("direct client");
        direct
            .preflight(&url)
            .await
            .expect("direct skips preflight");
        assert_eq!(quiet.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn direct_request_to_the_proxy_hostname_keeps_the_target_policy() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind canary");
        let port = listener.local_addr().expect("canary addr").port();
        // `NO_PROXY` sends this target straight to the host that also runs the
        // proxy, so the proxy's exemption must not apply.
        let snapshot = shale_net::SystemProxySnapshot::from_values(
            "",
            &format!("http://gateway.example.com:{port}"),
            "",
            "gateway.example.com",
            false,
        );
        let client = build_hardened_client(
            ProxyMode::System(snapshot),
            Some(Duration::from_secs(2)),
            Duration::from_secs(2),
            DnsPolicy::PublicOnly,
            Some(Arc::new(FixedResolver {
                addrs: vec![SocketAddr::new(
                    IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    0,
                )],
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })),
        )
        .expect("client");
        assert!(client.proxied_client.is_some());

        let err = client
            .get(format!("https://gateway.example.com:{port}/v1"))
            .send()
            .await
            .expect_err("loopback target");
        assert!(
            format!("{err:?}").contains("blocked by SSRF policy"),
            "{err:?}"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "blocked target was dialled"
        );
    }

    /// Resolves each listed name to its address and anything else to nothing.
    struct NamedResolver(Vec<(&'static str, &'static str)>);

    impl Resolve for NamedResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let addrs: Vec<SocketAddr> = self
                .0
                .iter()
                .filter(|(host, _)| *host == name.as_str())
                .map(|(_, ip)| SocketAddr::new(ip.parse().expect("ip"), 0))
                .collect();
            Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
        }
    }

    /// Answers every connection with `502` and records each request head.
    async fn recording_proxy() -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let port = listener.local_addr().expect("proxy addr").port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut socket = BufReader::new(socket);
                let mut head = String::new();
                while socket.read_line(&mut head).await.is_ok_and(|read| read > 2) {}
                recorded.lock().expect("request log").push(head);
                let _ = socket
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });
        (port, seen)
    }

    fn os_proxied_client(
        proxy: &str,
        bypass: &[&str],
        names: Vec<(&'static str, &'static str)>,
    ) -> HardenedClient {
        let settings = shale_net::OsProxySettings::new(None, Some(proxy), bypass, false)
            .expect("OS proxy settings");
        build_hardened_client(
            ProxyMode::System(SystemProxySnapshot::from_os_settings(settings, "")),
            Some(Duration::from_secs(2)),
            Duration::from_secs(2),
            DnsPolicy::PublicOnly,
            Some(Arc::new(NamedResolver(names))),
        )
        .expect("client")
    }

    #[tokio::test]
    async fn os_proxy_is_dialed_only_after_the_target_passes_dns_policy() {
        let (port, seen) = recording_proxy().await;
        // The proxy name resolves to loopback, which `PublicOnly` forbids for
        // targets but must not stop the proxy itself from being reached.
        let client = os_proxied_client(
            &format!("localhost:{port}"),
            &["direct.example.com"],
            vec![
                ("localhost", "127.0.0.1"),
                ("api.example.com", "93.184.216.34"),
                ("metadata.example.com", "169.254.169.254"),
                ("lan.example.com", "10.0.0.5"),
                ("direct.example.com", "10.0.0.5"),
            ],
        );

        for blocked in ["metadata.example.com", "lan.example.com"] {
            let sent = client.get(format!("https://{blocked}/")).send().await;
            assert!(
                matches!(&sent, Err(HttpSendError::Preflight(err))
                    if err.to_string().contains("blocked by SSRF policy")),
                "{blocked}: {sent:?}"
            );
        }
        // A bypassed host is dialed directly, so connect-time pinning rejects it.
        let sent = client.get("https://direct.example.com/").send().await;
        let Err(HttpSendError::Transport(err)) = sent else {
            panic!("bypassed private target must fail at connect time: {sent:?}");
        };
        assert!(
            format!("{err:?}").contains("blocked by SSRF policy"),
            "{err:?}"
        );
        assert!(
            seen.lock().expect("request log").is_empty(),
            "a blocked or bypassed target was sent to the proxy"
        );

        client
            .get("https://api.example.com/")
            .header("authorization", "Bearer sk-secret")
            .send()
            .await
            .expect_err("the fake proxy refuses the tunnel");
        let seen = seen.lock().expect("request log");
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].starts_with("CONNECT api.example.com:443 HTTP/1.1\r\n"));
        // The proxy only opens a tunnel. The key travels inside its TLS session.
        assert!(!seen[0].to_ascii_lowercase().contains("authorization"));
        assert!(!seen[0].contains("sk-secret"));
    }

    #[tokio::test]
    async fn os_proxy_host_dns_exemption_covers_only_the_proxy_name() {
        let guard = |ip: &'static str| {
            let client = os_proxied_client(
                "proxy.corp.example:8080",
                &["proxy.corp.example"],
                vec![("proxy.corp.example", ip), ("other.corp.example", ip)],
            );
            assert!(client.proxied_client.is_some());
            client.guard
        };
        let name = |host: &str| host.parse::<Name>().expect("name");
        let proxied = Url::parse("https://api.example.com/").expect("url");
        let resolver = guard("10.0.0.8").resolver_for(&proxied);
        assert!(resolver.resolve(name("proxy.corp.example")).await.is_ok());
        assert!(resolver.resolve(name("other.corp.example")).await.is_err());
        let metadata = guard("169.254.169.254").resolver_for(&proxied);
        assert!(metadata.resolve(name("proxy.corp.example")).await.is_err());

        // The bypass list makes a request to the proxy's own name direct, so it
        // must not inherit the exemption.
        let client = os_proxied_client(
            "proxy.corp.example:8080",
            &["proxy.corp.example"],
            vec![("proxy.corp.example", "10.0.0.8")],
        );
        let sent = client.get("https://proxy.corp.example/").send().await;
        let Err(HttpSendError::Transport(err)) = sent else {
            panic!("direct private target must fail at connect time: {sent:?}");
        };
        assert!(
            format!("{err:?}").contains("blocked by SSRF policy"),
            "{err:?}"
        );
    }

    #[test]
    fn pool_builds_new_clients_when_the_os_proxy_changes() {
        let settings = |proxy: &str| {
            let os = shale_net::OsProxySettings::new(None, Some(proxy), [""; 0], false);
            ProxySettings::from_snapshot(SystemProxySnapshot::from_os_settings(
                os.expect("OS proxy settings"),
                "",
            ))
        };
        let target = Url::parse("https://api.example.com/").expect("url");
        let proxy_of = |pool: &HttpClientPool| {
            let (stream, _) = pool
                .get_or_build(false, DnsPolicy::PublicOnly)
                .expect("client");
            assert!(stream.guard.is_proxied(&target));
            format!("{:?}", stream.guard)
        };
        let pool = HttpClientPool::new();
        pool.get_or_build(true, DnsPolicy::LoopbackOnly)
            .expect("direct client");

        let first = settings("first.corp:1");
        assert!(proxy_of(&pool.with_proxy_settings(first.clone())).contains("first.corp"));
        assert!(proxy_of(&pool.with_proxy_settings(first.clone())).contains("first.corp"));
        assert_eq!(pool.len(), 2, "unchanged settings must reuse the client");

        let second = settings("second.corp:1");
        assert_ne!(first.fingerprint(), second.fingerprint());
        let client = proxy_of(&pool.with_proxy_settings(second));
        assert!(client.contains("second.corp") && !client.contains("first.corp"));
        assert_eq!(pool.len(), 2, "the outdated client must be dropped");
    }

    #[test]
    fn only_public_endpoints_of_cloud_providers_honor_the_proxy() {
        for (kind, base_url, honors) in [
            (ProviderKind::OpenAi, "", true),
            (
                ProviderKind::OpenAiCompatible,
                "https://llm.example.com/v1",
                true,
            ),
            (
                ProviderKind::OpenAiCompatible,
                "https://192.168.1.20/v1",
                false,
            ),
            (
                ProviderKind::OpenAiCompatible,
                "https://gateway.lan/v1",
                false,
            ),
            (
                ProviderKind::OpenAiCompatible,
                "http://127.0.0.1:4000/v1",
                false,
            ),
            (ProviderKind::Ollama, "https://ollama.example.com", false),
        ] {
            let mut config = ProviderConfig::for_kind(kind);
            config.base_url = base_url.to_owned();
            assert_eq!(
                honors_proxy_settings(&config),
                honors,
                "{kind:?} {base_url}"
            );
        }
    }

    struct HangResolver;

    impl Resolve for HangResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            Box::pin(async { std::future::pending().await })
        }
    }

    #[tokio::test]
    async fn preflight_uses_the_client_timeout_when_dns_stalls() {
        let snapshot =
            shale_net::SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
        let client = build_hardened_client(
            ProxyMode::System(snapshot),
            Some(Duration::from_millis(40)),
            Duration::from_millis(40),
            DnsPolicy::PublicOnly,
            Some(Arc::new(HangResolver)),
        )
        .expect("client");
        let url = Url::parse("https://rebind.example.com/v1").expect("url");
        let started = tokio::time::Instant::now();
        let err = client.preflight(&url).await.expect_err("stalled DNS");
        assert!(
            matches!(err, shale_net::PreflightError::TimedOut { .. }),
            "unexpected error: {err}"
        );
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn http_client_pool_reuses_same_policy_and_segregates_dns_policies() {
        use shale_core::provider::ProviderConfig;

        let pool = HttpClientPool::new();
        assert!(pool.is_empty());

        let openai = ProviderConfig::for_kind(ProviderKind::OpenAi);
        let anthropic = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let google = ProviderConfig::for_kind(ProviderKind::Google);

        let _p1 = crate::build_provider_with_pool(&openai, Some(SecretKey::new("sk-1")), &pool)
            .expect("openai");
        assert_eq!(pool.len(), 1);

        let _p2 = crate::build_provider_with_pool(&anthropic, Some(SecretKey::new("sk-2")), &pool)
            .expect("anthropic");
        let _p3 = crate::build_provider_with_pool(&google, Some(SecretKey::new("sk-3")), &pool)
            .expect("google");
        assert_eq!(
            pool.len(),
            1,
            "public cloud providers must share one pooled (stream, meta) client pair"
        );

        let mut ollama_loopback = ProviderConfig::for_kind(ProviderKind::Ollama);
        ollama_loopback.base_url = "http://127.0.0.1:11434".to_owned();
        let _p4 = crate::build_provider_with_pool(&ollama_loopback, None, &pool)
            .expect("ollama loopback");
        assert_eq!(
            pool.len(),
            2,
            "loopback policy must be segregated from public policy"
        );

        let mut ollama_lan = ProviderConfig::for_kind(ProviderKind::Ollama);
        ollama_lan.base_url = "http://192.168.1.50:11434".to_owned();
        let _p5 = crate::build_provider_with_pool(&ollama_lan, None, &pool).expect("ollama lan");
        assert_eq!(
            pool.len(),
            3,
            "local-network policy must be segregated from loopback and public policies"
        );

        let mut custom_lan_https = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        custom_lan_https.base_url = "https://192.168.1.50/v1".to_owned();
        let _p6 = crate::build_provider_with_pool(
            &custom_lan_https,
            Some(SecretKey::new("sk-lan")),
            &pool,
        )
        .expect("custom lan https");
        assert_eq!(
            pool.len(),
            4,
            "PrivateOrPublic policy must be segregated from all other policies"
        );
    }

    #[tokio::test]
    async fn http_client_pool_reuses_tcp_keepalive_connection_across_rebuilt_providers() {
        use std::sync::atomic::AtomicUsize;

        use shale_core::provider::ProviderConfig;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let auth_headers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let accepts_srv = Arc::clone(&accepts);
        let requests_srv = Arc::clone(&requests);
        let auth_srv = Arc::clone(&auth_headers);

        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let requests_conn = Arc::clone(&requests_srv);
                let auth_conn = Arc::clone(&auth_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        for line in req_text.lines() {
                            if let Some(val) = line
                                .strip_prefix("authorization: ")
                                .or_else(|| line.strip_prefix("Authorization: "))
                            {
                                auth_conn.lock().expect("lock").push(val.trim().to_owned());
                            }
                        }
                        requests_conn.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"data":[{"id":"gpt-4o"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if stream.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let pool = HttpClientPool::new();
        let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
        cfg.base_url = format!("http://{addr}/v1");

        let p1 = crate::build_provider_with_pool(&cfg, Some(SecretKey::new("sk-first")), &pool)
            .expect("provider 1");
        let p2 = crate::build_provider_with_pool(&cfg, Some(SecretKey::new("sk-second")), &pool)
            .expect("provider 2");
        assert_eq!(pool.len(), 1);

        let m1 = p1.list_models().await.expect("list_models 1");
        let m2 = p2.list_models().await.expect("list_models 2");
        assert_eq!(m1.len(), 1);
        assert_eq!(m2.len(), 1);

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "rebuilt providers sharing HttpClientPool must reuse the keep-alive TCP connection"
        );
        let seen = auth_headers.lock().expect("lock").clone();
        assert_eq!(seen, vec!["Bearer sk-first", "Bearer sk-second"]);

        server.abort();
    }

    #[test]
    fn shared_discovery_clients_reuse_instance_and_segregate_dns_policies() {
        let lb1 = shared_loopback_discovery_client().expect("loopback discovery client 1");
        let lb2 = shared_loopback_discovery_client().expect("loopback discovery client 2");
        assert!(
            std::ptr::eq(lb1, lb2),
            "repeated LoopbackOnly discovery calls must reuse the same HardenedClient instance"
        );

        let lan1 =
            shared_local_network_discovery_client().expect("local-network discovery client 1");
        let lan2 =
            shared_local_network_discovery_client().expect("local-network discovery client 2");
        assert!(
            std::ptr::eq(lan1, lan2),
            "repeated LocalNetwork discovery calls must reuse the same HardenedClient instance"
        );

        assert!(
            !std::ptr::eq(lb1, lan1),
            "LoopbackOnly and LocalNetwork discovery clients must remain distinct instances"
        );
    }

    /// A server that accepts the connection but never finishes the TLS handshake
    /// runs into the connect timeout without any external network access.
    #[tokio::test]
    async fn connect_timeouts_are_repeated_for_streams_but_not_for_metadata() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let url = format!("https://{}/v1", listener.local_addr().expect("addr"));
        let connections = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&connections);
        let server = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                open.push(sock);
            }
        });
        let client = build_client(
            true,
            None,
            Duration::from_millis(200),
            DnsPolicy::LoopbackOnly,
        )
        .expect("client");
        let ctx = ReqCtx {
            label: "Test",
            secret: None,
            retry: RetryRule::Transient,
        };

        let err = get_json(|| client.get(&url), &ctx)
            .await
            .expect_err("no handshake");
        assert!(matches!(err, ProviderError::Network(_)), "{err:?}");
        assert_eq!(connections.swap(0, Ordering::SeqCst), 1);

        let err = send_request(
            || client.post(&url),
            &ctx,
            &CancellationToken::new(),
            &mut 0,
            Some(Duration::from_secs(30)),
        )
        .await
        .expect_err("no handshake");
        assert!(matches!(err, ProviderError::Network(_)), "{err:?}");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            u64::from(MAX_TRANSIENT_RETRIES) + 1
        );
        server.abort();
    }

    #[test]
    fn zero_provider_delay_uses_the_normal_backoff() {
        for stated in [None, Some(Duration::ZERO)] {
            let mut attempts = 0;
            let wait = take_retry(&mut attempts, stated).expect("retry");
            assert!(wait >= Duration::from_millis(150), "{stated:?}: {wait:?}");
        }
        let stated = Duration::from_millis(30);
        assert_eq!(take_retry(&mut 0, Some(stated)), Some(stated));
    }

    #[tokio::test]
    async fn hardened_request_timeout_bounds_proxied_dns_preflight_and_transport() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Proxied DNS preflight respects per-request `.timeout(...)` even when the
        //    shared client itself has no total timeout and a long connect timeout.
        let snapshot =
            shale_net::SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
        let proxied_client = build_hardened_client(
            ProxyMode::System(snapshot),
            None,
            CONNECT_TIMEOUT,
            DnsPolicy::PublicOnly,
            Some(Arc::new(HangResolver)),
        )
        .expect("proxied client");

        let started = tokio::time::Instant::now();
        let err = proxied_client
            .get("https://rebind.example.com/v1")
            .timeout(Duration::from_millis(50))
            .send()
            .await
            .expect_err("stalled proxied DNS must respect per-request timeout");
        assert!(
            matches!(
                err,
                HttpSendError::Preflight(shale_net::PreflightError::TimedOut { timeout })
                    if timeout == Duration::from_millis(50)
            ),
            "expected preflight timeout with 50ms budget, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "per-request preflight timeout took too long: {:?}",
            started.elapsed()
        );

        // 2. Direct shared client (no client-level total timeout) enforces per-request
        //    `.timeout(...)` on both stalled response headers and stalled response bodies.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let srv = tokio::spawn(async move {
            // Request 1: stall before sending any response headers.
            if let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 512];
                    let _ = sock.read(&mut req_buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
            // Request 2: send headers immediately, then stall mid-body.
            if let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 512];
                    let _ = sock.read(&mut req_buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n{\"partial\":")
                        .await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let client = shared_loopback_discovery_client().expect("shared loopback client");
        let url = format!("http://{addr}/probe");

        let t0 = tokio::time::Instant::now();
        let header_err = client
            .get(&url)
            .timeout(Duration::from_millis(60))
            .send()
            .await
            .expect_err("stalled headers must time out");
        assert!(
            matches!(header_err, HttpSendError::Transport(ref e) if e.is_timeout()),
            "expected transport timeout on stalled headers, got {header_err:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "stalled headers exceeded per-request timeout: {:?}",
            t0.elapsed()
        );

        let t1 = tokio::time::Instant::now();
        let resp = client
            .get(&url)
            .timeout(Duration::from_millis(80))
            .send()
            .await
            .expect("headers arrive immediately");
        let partial = read_body_capped(resp, 4096).await;
        assert_eq!(partial, "{\"partial\":");
        assert!(
            t1.elapsed() < Duration::from_millis(500),
            "stalled body exceeded per-request timeout: {:?}",
            t1.elapsed()
        );

        srv.abort();
    }
}
