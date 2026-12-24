//! Resolve a proxied target hostname before reqwest sends the request.
//!
//! Reqwest's connect-time [`Resolve`](reqwest::dns::Resolve) implementation runs
//! only for the socket it opens. With `HTTP_PROXY`, `HTTPS_PROXY`, or
//! `ALL_PROXY` set, or a proxy configured in the OS network settings, that
//! socket is the proxy, and the proxy resolves the target hostname.
//! [`DnsProxyGuard::preflight`] closes that gap by running the same validating
//! resolver against the target, bounded by the caller's connect/operation
//! timeout.
//!
//! A direct connection (no proxy, or a `NO_PROXY` hit) is left to connect-time
//! validation, which pins the addresses reqwest actually dials. Preflight
//! accepts a time-of-check/time-of-use window because the proxy resolves the
//! name again.
//!
//! A proxy setting that reqwest rejects is the exception: the request goes out
//! directly, but the target is still resolved and checked first, so a value this
//! crate cannot use never turns the check off.
//!
//! The proxy itself is chosen by the user and often runs on this machine or the
//! LAN, so its hostname may resolve to addresses the target policy refuses.
//! [`DnsProxyGuard::resolver_for`] grants that only to connections that go to
//! the proxy. The target is always checked against the plain policy, even when
//! it has the same hostname as the proxy.

use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::dns::{Name, Resolve};

use crate::ip::DnsPolicy;
use crate::proxy_env::SystemProxySnapshot;
use crate::resolver::ValidatingDnsResolver;

/// How [`DnsProxyGuard`] decides whether the target hostname must be resolved
/// before the request is handed to reqwest.
#[derive(Clone, Debug)]
pub enum ProxyCheck {
    /// Client was built with `.no_proxy()`. Connect-time DNS validation applies.
    Never,
    /// Honor the process proxy environment or OS proxy settings captured at
    /// client construction.
    System(SystemProxySnapshot),
    /// An explicit proxy is installed. Every domain target is resolved first.
    /// `proxy_host` is that proxy's host, as returned by
    /// [`proxy_host`](crate::proxy_host).
    Always { proxy_host: Option<String> },
}

impl ProxyCheck {
    /// Proxy hostnames that reqwest looks up. IP literals never reach a resolver.
    fn proxy_host_names(&self) -> Vec<String> {
        let hosts: Vec<&str> = match self {
            Self::Never => Vec::new(),
            Self::System(snapshot) => snapshot.proxy_hosts().collect(),
            Self::Always { proxy_host } => proxy_host.as_deref().into_iter().collect(),
        };
        hosts
            .into_iter()
            .filter(|host| host.parse::<IpAddr>().is_err())
            .map(str::to_owned)
            .collect()
    }
}

/// Routes `builder` through the OS proxy in `snapshot`, if there is one.
///
/// Reqwest asks the same snapshot as [`DnsProxyGuard`] for every request, so a
/// target cannot be proxied without having been preflighted. Without OS
/// settings the builder is unchanged and reqwest applies the environment.
#[must_use]
pub fn apply_os_proxy(
    builder: reqwest::ClientBuilder,
    snapshot: &SystemProxySnapshot,
) -> reqwest::ClientBuilder {
    if snapshot.os_proxy().is_none() {
        return builder;
    }
    let snapshot = snapshot.clone();
    builder.proxy(reqwest::Proxy::custom(move |url| {
        snapshot
            .os_proxy_url(url.scheme(), url.host_str()?)
            .map(str::to_owned)
    }))
}

/// Failure of a proxied target lookup.
#[derive(Debug, thiserror::Error)]
pub enum PreflightError {
    /// The validating resolver did not finish within the caller's timeout.
    #[error("DNS lookup timed out after {}ms", timeout.as_millis())]
    TimedOut { timeout: Duration },
    /// The name was missing, empty, blocked, or otherwise rejected.
    #[error("{0}")]
    Failed(String),
}

/// Holds the validating resolver and applies it to proxied target hostnames.
#[derive(Clone)]
pub struct DnsProxyGuard {
    /// Applies the plain policy to every name.
    target_resolver: Arc<ValidatingDnsResolver>,
    /// Also accepts the proxy's own hostname on loopback or a private address.
    /// `None` when no proxy is configured by name.
    proxy_resolver: Option<Arc<ValidatingDnsResolver>>,
    check: ProxyCheck,
}

impl std::fmt::Debug for DnsProxyGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DnsProxyGuard")
            .field("check", &self.check)
            .finish_non_exhaustive()
    }
}

impl DnsProxyGuard {
    /// Validates the addresses returned by `inner` against `policy`, and
    /// preflights the targets selected by `check`.
    #[must_use]
    pub fn new(inner: Arc<dyn Resolve>, policy: DnsPolicy, check: ProxyCheck) -> Self {
        let proxy_hosts = check.proxy_host_names();
        let proxy_resolver = (!proxy_hosts.is_empty()).then(|| {
            Arc::new(
                ValidatingDnsResolver::with_resolver(Arc::clone(&inner), policy)
                    .allowing_proxy_hosts(proxy_hosts),
            )
        });
        Self {
            target_resolver: Arc::new(ValidatingDnsResolver::with_resolver(inner, policy)),
            proxy_resolver,
            check,
        }
    }

    /// Connect-time resolver for a client that opens connections to targets.
    #[must_use]
    pub fn target_resolver(&self) -> Arc<ValidatingDnsResolver> {
        Arc::clone(&self.target_resolver)
    }

    /// Connect-time resolver for a client that sends only proxied requests, or
    /// `None` when [`Self::target_resolver`] serves those as well.
    #[must_use]
    pub fn proxy_resolver(&self) -> Option<Arc<ValidatingDnsResolver>> {
        self.proxy_resolver.clone()
    }

    /// Connect-time resolver for a client that sends requests only to `url`.
    #[must_use]
    pub fn resolver_for(&self, url: &Url) -> Arc<ValidatingDnsResolver> {
        match &self.proxy_resolver {
            Some(resolver) if self.is_proxied(url) => Arc::clone(resolver),
            _ => self.target_resolver(),
        }
    }

    /// Resolves `url`'s hostname when a proxy would otherwise hide it from the
    /// connect-time resolver. IP literals are skipped: blocked addresses are
    /// rejected when the URL is validated, and they are not DNS names.
    ///
    /// `timeout` bounds the lookup so a stalled resolver cannot outlive the
    /// caller's connect or operation timeout.
    ///
    /// # Errors
    /// Returns [`PreflightError::TimedOut`] when the lookup exceeds `timeout`,
    /// or [`PreflightError::Failed`] when the name is missing, empty, or fails
    /// the validating resolver.
    pub async fn preflight(&self, url: &Url, timeout: Duration) -> Result<(), PreflightError> {
        let Some(host) = url.domain() else {
            return Ok(());
        };
        if !self.is_proxied(url) && !self.has_rejected_proxy(url) {
            return Ok(());
        }
        let name = Name::from_str(host).map_err(|err| PreflightError::Failed(err.to_string()))?;
        let resolved = tokio::time::timeout(timeout, self.target_resolver.resolve(name)).await;
        let addrs = match resolved {
            Ok(Ok(addrs)) => addrs,
            Ok(Err(err)) => return Err(PreflightError::Failed(err.to_string())),
            Err(_) => return Err(PreflightError::TimedOut { timeout }),
        };
        // The validating resolver checks addresses before returning. Drain the
        // list so a lazy implementation cannot skip that work.
        for _addr in addrs {}
        Ok(())
    }

    /// Returns `true` when a request to `url` goes through a proxy.
    #[must_use]
    pub fn is_proxied(&self, url: &Url) -> bool {
        match &self.check {
            ProxyCheck::Never => false,
            ProxyCheck::Always { .. } => true,
            ProxyCheck::System(snapshot) => {
                let Some(host) = host_for_no_proxy(url) else {
                    return false;
                };
                snapshot.intercepts(url.scheme(), &host)
            }
        }
    }

    /// Returns `true` when a proxy is set for `url` but reqwest cannot use it.
    /// Kept apart from [`Self::is_proxied`], which also selects the resolver
    /// that exempts the proxy's hostname: this request connects directly.
    fn has_rejected_proxy(&self, url: &Url) -> bool {
        match &self.check {
            ProxyCheck::Never | ProxyCheck::Always { .. } => false,
            ProxyCheck::System(snapshot) => host_for_no_proxy(url)
                .is_some_and(|host| snapshot.rejected_proxy_for(url.scheme(), &host)),
        }
    }
}

fn host_for_no_proxy(url: &Url) -> Option<String> {
    if let Some(domain) = url.domain() {
        return Some(domain.to_owned());
    }
    let host = url.host_str()?;
    Some(
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::{Addrs, Resolving};
    use std::net::SocketAddr;

    struct HangResolver;

    impl Resolve for HangResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            Box::pin(async { std::future::pending().await })
        }
    }

    #[tokio::test]
    async fn preflight_times_out_and_direct_mode_does_not_resolve() {
        let url = Url::parse("https://rebind.example.com/v1").expect("url");
        let timeout = Duration::from_millis(40);
        let snapshot = SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
        let guard = DnsProxyGuard::new(
            Arc::new(HangResolver),
            DnsPolicy::PublicOnly,
            ProxyCheck::System(snapshot),
        );
        let started = tokio::time::Instant::now();
        let err = guard
            .preflight(&url, timeout)
            .await
            .expect_err("stalled DNS");
        assert!(
            matches!(err, PreflightError::TimedOut { .. }),
            "unexpected error: {err}"
        );
        assert!(started.elapsed() < Duration::from_millis(500));

        let direct = DnsProxyGuard::new(
            Arc::new(HangResolver),
            DnsPolicy::PublicOnly,
            ProxyCheck::Never,
        );
        let started = tokio::time::Instant::now();
        direct
            .preflight(&url, timeout)
            .await
            .expect("direct mode skips DNS");
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    struct FixedResolver(IpAddr);

    impl Resolve for FixedResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            let addr = SocketAddr::new(self.0, 0);
            Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as Addrs) })
        }
    }

    async fn resolves(resolver: &ValidatingDnsResolver, host: &str) -> bool {
        let name = Name::from_str(host).expect("name");
        resolver.resolve(name).await.is_ok()
    }

    #[tokio::test]
    async fn only_the_exact_proxy_host_may_be_local_and_only_when_proxied() {
        let timeout = Duration::from_secs(1);
        let guard = |ip: &str| {
            let snapshot = SystemProxySnapshot::from_values(
                "",
                "http://Proxy.internal:8080",
                "",
                "direct.example.com,direct.proxy.internal",
                false,
            );
            DnsProxyGuard::new(
                Arc::new(FixedResolver(ip.parse().expect("ip"))),
                DnsPolicy::PublicOnly,
                ProxyCheck::System(snapshot),
            )
        };
        let proxied = Url::parse("https://api.example.com/").expect("url");
        for ip in ["127.0.0.1", "::1", "10.0.0.8"] {
            let guard = guard(ip);
            let resolver = guard.resolver_for(&proxied);
            assert!(resolves(&resolver, "proxy.internal").await, "{ip}");
            for other in ["api.example.com", "sub.proxy.internal", "internal"] {
                assert!(!resolves(&resolver, other).await, "{other} at {ip}");
            }

            // A target is refused even if it shares the proxy's hostname.
            for target in ["https://api.example.com/", "https://proxy.internal/"] {
                let url = Url::parse(target).expect("url");
                let err = guard.preflight(&url, timeout).await.expect_err(target);
                assert!(err.to_string().contains("blocked by SSRF policy"), "{err}");
            }

            // Direct connections never get the exemption: `NO_PROXY` hits, and
            // schemes without a proxy.
            for direct in ["https://direct.example.com/", "http://proxy.internal/"] {
                let url = Url::parse(direct).expect("url");
                let resolver = guard.resolver_for(&url);
                assert!(!resolves(&resolver, "proxy.internal").await, "{direct}");
            }
        }

        let resolver = guard("169.254.169.254").resolver_for(&proxied);
        assert!(!resolves(&resolver, "proxy.internal").await);
    }

    #[tokio::test]
    async fn target_is_checked_for_every_spelling_of_the_proxy_setting() {
        let timeout = Duration::from_secs(1);
        let target = Url::parse("https://api.example.com/").expect("url");
        // (`HTTPS_PROXY`, whether reqwest sends the request to that proxy)
        for (value, proxied) in [
            ("http://proxy.internal:3128", true),
            ("HTTP://proxy.internal:3128", true),
            ("HtTpS://proxy.internal:3128", true),
            ("proxy.internal:3128", true),
            ("socks5h://proxy.internal:1080", true),
            ("SOCKS5H://proxy.internal:1080", false),
            ("ftp://proxy.internal", false),
            (" http://proxy.internal:3128", false),
            ("http://", false),
        ] {
            let guard = DnsProxyGuard::new(
                Arc::new(FixedResolver("10.0.0.5".parse().expect("ip"))),
                DnsPolicy::PublicOnly,
                ProxyCheck::System(SystemProxySnapshot::from_values("", value, "", "", false)),
            );
            let err = guard.preflight(&target, timeout).await.expect_err(value);
            assert!(err.to_string().contains("blocked by SSRF policy"), "{err}");

            assert_eq!(guard.is_proxied(&target), proxied, "{value:?}");
            // Only a proxy that is really used may have a local address.
            let resolver = guard.resolver_for(&target);
            assert_eq!(
                resolves(&resolver, "proxy.internal").await,
                proxied,
                "{value:?}"
            );
        }
    }
}
