//! Hardened HTTP client construction, pooling, proxy preflight guards, and sensitive headers.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::dns::Resolve;
use reqwest::header::HeaderValue;
use shale_core::provider::SecretKey;
use url::Url;

use crate::error::ProviderError;
use crate::proxy_dns::{DnsProxyGuard, PreflightError, ProxyCheck, SystemProxySnapshot};

use super::dns::{DnsPolicy, SystemDnsResolver, ValidatingDnsResolver};
use super::{CONNECT_TIMEOUT, METADATA_TIMEOUT};

/// Whether outbound requests may traverse a proxy.
///
/// `Direct` installs `.no_proxy()` so connect-time DNS validation sees the
/// target. `System` keeps reqwest's env proxy and preflights targets the
/// snapshot says would be proxied. `Explicit` is the hermetic test path: an
/// injected proxy, with every domain target validated before connect.
#[derive(Clone)]
pub(crate) enum ProxyMode {
    Direct,
    System(SystemProxySnapshot),
    Explicit(reqwest::Proxy),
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
        Ok(Self::Explicit(proxy))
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
        self.client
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
/// with [`HardenedRequest::timeout`].
pub(crate) fn shared_loopback_discovery_client() -> Result<&'static HardenedClient, ProviderError> {
    shared_discovery_client(&LOOPBACK_DISCOVERY_CLIENT, DnsPolicy::LoopbackOnly)
}

/// Returns a lazily initialized shared direct (`.no_proxy()`) [`HardenedClient`]
/// for local-network server auto-detection (`DnsPolicy::LocalNetwork`).
///
/// The shared client has no fixed total timeout; callers must bound each probe
/// with [`HardenedRequest::timeout`].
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
    let built = build_client(true, None, CONNECT_TIMEOUT, policy)?;
    let _ = slot.set(built);
    slot.get().ok_or_else(|| {
        ProviderError::InvalidConfig("failed to initialize shared discovery HTTP client".to_owned())
    })
}

/// Builds a hardened `reqwest` client: connect timeout, connect-time DNS
/// validation ([`ValidatingDnsResolver`]), no redirects, no compression (keeps
/// SSE unbuffered), optional proxy bypass.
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
    proxy_env_fingerprint: [u8; 32],
}

/// Computes a SHA-256 fingerprint of the process proxy environment variables
/// inspected by `reqwest` so proxy URLs/credentials are never retained in pool
/// keys while any proxy env change still produces a fresh client.
fn proxy_env_fingerprint() -> [u8; 32] {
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
    crate::updater::sha256(&buf)
}

/// Scoped pool of hardened `(stream, meta)` HTTP client pairs keyed by
/// `(bypass_proxy, DnsPolicy, proxy_env_fingerprint)`.
///
/// Reusing an `HttpClientPool` across provider constructions avoids rebuilding
/// TLS root stores and TCP/HTTP2 connection pools while strictly segregating
/// clients by [`DnsPolicy`] and proxy mode so connect-time DNS pinning
/// ([`ValidatingDnsResolver`]) and SSRF invariants are preserved.
#[derive(Debug, Default)]
pub struct HttpClientPool {
    entries: std::sync::Mutex<
        std::collections::HashMap<ClientPoolKey, (HardenedClient, HardenedClient)>,
    >,
}

impl HttpClientPool {
    /// Creates an empty scoped HTTP client pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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
        let key = ClientPoolKey {
            bypass_proxy,
            policy,
            proxy_env_fingerprint: if bypass_proxy {
                [0u8; 32]
            } else {
                proxy_env_fingerprint()
            },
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
        let built = build_provider_clients(bypass_proxy, None, policy, None)?;
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.entry(key).or_insert(built);
        Ok((entry.0.clone(), entry.1.clone()))
    }
}

/// Builds a hardened client with an explicit [`ProxyMode`].
pub(crate) fn build_hardened_client(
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
    let validating = Arc::new(ValidatingDnsResolver::with_resolver(inner, policy));
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::clone(&validating))
        .user_agent(concat!("Shale/", env!("CARGO_PKG_VERSION")));
    if let Some(timeout) = total_timeout {
        builder = builder.timeout(timeout);
    }
    let check = match &mode {
        ProxyMode::Direct => {
            builder = builder.no_proxy();
            ProxyCheck::Never
        }
        ProxyMode::System(snapshot) => ProxyCheck::System(snapshot.clone()),
        ProxyMode::Explicit(proxy) => {
            builder = builder.proxy(proxy.clone());
            ProxyCheck::Always
        }
    };
    let client = builder.build().map_err(|err| {
        ProviderError::InvalidConfig(format!(
            "failed to build HTTP client: {}",
            err.without_url()
        ))
    })?;
    Ok(HardenedClient {
        client,
        guard: DnsProxyGuard::new(validating, check),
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
