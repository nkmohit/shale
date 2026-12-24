//! Connect-time DNS validation.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::ip::{DnsPolicy, is_blocked_ip};

/// Default system DNS resolver backed by `tokio::net::lookup_host`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDnsResolver;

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

/// Connect-time DNS resolver that validates every resolved IP address against a
/// [`DnsPolicy`] before handing the pinned `SocketAddr`s to `reqwest`,
/// preventing DNS-based SSRF and DNS rebinding.
pub struct ValidatingDnsResolver {
    inner: Arc<dyn Resolve>,
    policy: DnsPolicy,
    proxy_hosts: Vec<String>,
}

impl ValidatingDnsResolver {
    /// Creates a validating resolver backed by the OS DNS resolver.
    #[must_use]
    pub fn new(policy: DnsPolicy) -> Self {
        Self {
            inner: Arc::new(SystemDnsResolver),
            policy,
            proxy_hosts: Vec::new(),
        }
    }

    /// Wraps a custom [`Resolve`] implementation (useful for testing).
    #[must_use]
    pub fn with_resolver(inner: Arc<dyn Resolve>, policy: DnsPolicy) -> Self {
        Self {
            inner,
            policy,
            proxy_hosts: Vec::new(),
        }
    }

    /// Lets exactly the names in `proxy_hosts` resolve to loopback and private
    /// addresses, where proxies chosen by the user commonly run. Addresses in
    /// [`is_blocked_ip`] stay refused, and every other name keeps the policy.
    ///
    /// The resolver cannot tell why a name is looked up, so it may only serve
    /// connections that go to a proxy. [`DnsProxyGuard`](crate::DnsProxyGuard)
    /// makes that choice.
    #[must_use]
    pub(crate) fn allowing_proxy_hosts(mut self, proxy_hosts: Vec<String>) -> Self {
        self.proxy_hosts = proxy_hosts;
        self
    }

    /// Returns the active [`DnsPolicy`] enforced by this resolver.
    #[must_use]
    pub const fn policy(&self) -> DnsPolicy {
        self.policy
    }
}

impl Resolve for ValidatingDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let inner = Arc::clone(&self.inner);
        let policy = self.policy;
        let is_proxy = self
            .proxy_hosts
            .iter()
            .any(|host| host.eq_ignore_ascii_case(name.as_str()));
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
                let allowed = if is_proxy {
                    !is_blocked_ip(ip)
                } else {
                    policy.allows(ip)
                };
                if !allowed {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("resolved IP `{ip}` is blocked by SSRF policy ({policy:?})"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}
