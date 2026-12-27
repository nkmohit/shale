//! HTTP clients that check every address they connect to, and the pool that shares them.

use std::sync::atomic::AtomicU8;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use reqwest::dns::Resolve;
use reqwest::header::HeaderValue;
use shale_core::provider::SecretKey;
use shale_net::{
    DnsPolicy, DnsProxyGuard, PreflightError, ProxyCheck, SystemDnsResolver, ValidatingDnsResolver,
    apply_os_proxy, apply_trust_roots,
};
use url::Url;

use crate::error::ProviderError;

use super::proxy::{ProxyMode, ProxySettings};
use super::request::FallbackUrl;
use super::{CONNECT_TIMEOUT, METADATA_TIMEOUT};

/// Reqwest client plus the guard that validates proxied target hostnames.
///
/// Requests are sent through [`HardenedClient::get`] / [`HardenedClient::post`]
/// and [`HardenedRequest::send`], which always preflight. The inner client is
/// not exposed, so a caller cannot `get(url).send()` on a raw reqwest client
/// and skip the check.
#[derive(Clone)]
pub(crate) struct HardenedClient {
    pub(super) client: reqwest::Client,
    /// Sends the proxied requests when the proxy is configured by name. Only
    /// this client's resolver accepts the proxy's hostname on loopback or a
    /// private address, so a direct request to that hostname stays restricted.
    pub(super) proxied_client: Option<reqwest::Client>,
    pub(super) guard: DnsProxyGuard,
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
    pub(super) client: HardenedClient,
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

    #[cfg(test)]
    pub(crate) fn dns_policy(&self) -> DnsPolicy {
        self.guard.target_resolver().policy()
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

/// Returns whether `raw` looks like a compact JSON Web Token (`header.payload.signature`)
/// with a base64url JSON header (`eyJ...`), matching Microsoft Entra ID access tokens.
fn looks_like_jwt(raw: &str) -> bool {
    if !raw.starts_with("eyJ") {
        return false;
    }
    let mut parts = raw.split('.');
    let is_b64url = |seg: &str| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(header), Some(payload), Some(sig), None)
            if is_b64url(header) && is_b64url(payload) && is_b64url(sig)
    )
}

/// Inserts the appropriate sensitive authentication header for an OpenAI-family
/// request targeting `base_url`.
///
/// - On non-Azure endpoints, always sends `Authorization: Bearer <secret>`.
/// - On Azure OpenAI endpoints (`*.openai.azure.com` or
///   `*.cognitiveservices.azure.com`):
///   - Secrets explicitly prefixed with `Bearer ` (case-insensitive) have the
///     prefix stripped and are sent as `Authorization: Bearer <token>`.
///   - Compact JWTs (such as Microsoft Entra ID access tokens) are sent as
///     `Authorization: Bearer <token>`.
///   - All other secrets are treated as Azure API keys and sent in `api-key`.
pub(crate) fn insert_openai_auth_header(
    headers: &mut reqwest::header::HeaderMap,
    base_url: &str,
    key: &SecretKey,
    label: &str,
) -> Result<(), ProviderError> {
    if super::url::is_azure_openai_url(base_url) {
        let raw = key.expose();
        if raw
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
        {
            let token = raw[7..].trim_start();
            if token.is_empty() {
                return Err(ProviderError::InvalidConfig(format!(
                    "{label}: Bearer token is empty"
                )));
            }
            let token_key = SecretKey::new(token);
            let hv = sensitive_header("Bearer ", &token_key, label)?;
            headers.insert(reqwest::header::AUTHORIZATION, hv);
        } else if looks_like_jwt(raw) {
            let hv = sensitive_header("Bearer ", key, label)?;
            headers.insert(reqwest::header::AUTHORIZATION, hv);
        } else {
            let hv = sensitive_header("", key, label)?;
            headers.insert(reqwest::header::HeaderName::from_static("api-key"), hv);
        }
        return Ok(());
    }
    let hv = sensitive_header("Bearer ", key, label)?;
    headers.insert(reqwest::header::AUTHORIZATION, hv);
    Ok(())
}
