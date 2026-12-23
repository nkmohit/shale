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

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::dns::{Name, Resolve};

pub(crate) use shale_core::proxy_env::SystemProxySnapshot;

/// How [`DnsProxyGuard`] decides whether the target hostname must be resolved
/// before the request is handed to reqwest.
#[derive(Clone, Debug)]
pub(crate) enum ProxyCheck {
    /// Client was built with `.no_proxy()`. Connect-time DNS validation applies.
    Never,
    /// Honor the process proxy environment or OS proxy settings captured at
    /// client construction.
    System(SystemProxySnapshot),
    /// An explicit proxy is installed. Every domain target is resolved first.
    Always,
}

/// Routes `builder` through the OS proxy in `snapshot`, if there is one.
///
/// Reqwest asks the same snapshot as [`DnsProxyGuard`] for every request, so a
/// target cannot be proxied without having been preflighted. Without OS
/// settings the builder is unchanged and reqwest applies the environment.
pub(crate) fn apply_os_proxy(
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
#[derive(Debug)]
pub(crate) enum PreflightError {
    /// The validating resolver did not finish within the caller's timeout.
    TimedOut { timeout: Duration },
    /// The name was missing, empty, blocked, or otherwise rejected.
    Failed(String),
}

impl std::fmt::Display for PreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut { timeout } => {
                write!(f, "DNS lookup timed out after {}ms", timeout.as_millis())
            }
            Self::Failed(message) => f.write_str(message),
        }
    }
}

/// Holds the validating resolver and applies it to proxied target hostnames.
#[derive(Clone)]
pub(crate) struct DnsProxyGuard {
    resolver: Arc<dyn Resolve>,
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
    pub(crate) fn new(resolver: Arc<dyn Resolve>, check: ProxyCheck) -> Self {
        Self { resolver, check }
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
    pub(crate) async fn preflight(
        &self,
        url: &Url,
        timeout: Duration,
    ) -> Result<(), PreflightError> {
        let Some(host) = url.domain() else {
            return Ok(());
        };
        if !self.must_preflight(url) {
            return Ok(());
        }
        let name = Name::from_str(host).map_err(|err| PreflightError::Failed(err.to_string()))?;
        let resolved = tokio::time::timeout(timeout, self.resolver.resolve(name)).await;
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

    fn must_preflight(&self, url: &Url) -> bool {
        match &self.check {
            ProxyCheck::Never => false,
            ProxyCheck::Always => true,
            ProxyCheck::System(snapshot) => {
                let Some(host) = host_for_no_proxy(url) else {
                    return false;
                };
                // A request aimed at the proxy server itself is always checked:
                // connect-time DNS may treat that one name more leniently.
                snapshot.intercepts(url.scheme(), &host) || snapshot.is_os_proxy_host(&host)
            }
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
    use reqwest::dns::Resolving;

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
        let guard = DnsProxyGuard::new(Arc::new(HangResolver), ProxyCheck::System(snapshot));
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

        let direct = DnsProxyGuard::new(Arc::new(HangResolver), ProxyCheck::Never);
        let started = tokio::time::Instant::now();
        direct
            .preflight(&url, timeout)
            .await
            .expect("direct mode skips DNS");
        assert!(started.elapsed() < Duration::from_millis(200));
    }
}
