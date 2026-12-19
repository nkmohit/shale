//! SSRF-safe base URL validation, IP classification, and connect-time DNS resolution.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use shale_core::provider::ProviderKind;
use url::Url;

use crate::error::ProviderError;

/// Classification of a validated base URL host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostClass {
    Loopback,
    Private,
    Public,
}

/// Connect-time IP validation policy enforced by [`ValidatingDnsResolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DnsPolicy {
    /// Allow only globally routable public IPs: blocks metadata/special-use
    /// ranges ([`is_blocked_ip`]), RFC 1918 / ULA private IPs ([`is_private_ip`]),
    /// and loopback IPs ([`is_loopback_ip`]).
    ///
    /// Used for cloud provider endpoints and remote release update checks.
    PublicOnly,
    /// Allow only loopback IPs (`127.0.0.0/8`, `::1`, `::ffff:127.0.0.0/104`).
    ///
    /// Used for explicit loopback URLs (local discovery, loopback mocks,
    /// `http://localhost:...`).
    LoopbackOnly,
    /// Allow loopback and private LAN IPs (`10/8`, `172.16/12`, `192.168/16`,
    /// `fc00::/7` excluding `fd00:ec2::/32`), while blocking public IPs and all
    /// metadata/special-use ranges ([`is_blocked_ip`]).
    ///
    /// Used for local providers (Ollama / LM Studio) on LAN networks.
    LocalNetwork,
    /// Allow private LAN and public IPs while blocking loopback and all
    /// metadata/special-use ranges ([`is_blocked_ip`]).
    ///
    /// Used for explicit `https://` private/LAN custom endpoints on non-local
    /// providers.
    PrivateOrPublic,
}

impl DnsPolicy {
    /// Returns `true` if `ip` is permitted by this connect-time DNS policy.
    #[must_use]
    pub fn allows(self, ip: IpAddr) -> bool {
        if is_blocked_ip(ip) {
            return false;
        }
        match self {
            Self::PublicOnly => !is_loopback_ip(ip) && !is_private_ip(ip),
            Self::LoopbackOnly => is_loopback_ip(ip),
            Self::LocalNetwork => is_loopback_ip(ip) || is_private_ip(ip),
            Self::PrivateOrPublic => !is_loopback_ip(ip),
        }
    }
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

/// Returns `true` if `ip` is a loopback address (`127.0.0.0/8`, `::1`, or
/// IPv4-mapped `::ffff:127.0.0.0/104`).
#[must_use]
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Returns `true` if `ip` belongs to an unconditionally blocked metadata,
/// link-local, unspecified/"this network", shared/CGNAT, multicast, reserved,
/// broadcast, deprecated IPv4-compatible IPv6, or IPv6 transition range.
///
/// IPv6 loopback (`::1`) and IPv4-mapped loopback (`::ffff:127.0.0.1`) return
/// `false` here so loopback-allowed clients can explicitly permit them via
/// [`DnsPolicy::LoopbackOnly`] or [`DnsPolicy::LocalNetwork`], while
/// [`DnsPolicy::PublicOnly`] and [`DnsPolicy::PrivateOrPublic`] block them.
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
            // Explicitly preserve IPv6 loopback (`::1`) before inspecting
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

/// Returns `true` if `ip` is a non-blocked RFC 1918 IPv4 address (direct or
/// IPv4-mapped IPv6) or IPv6 Unique Local Address (`fc00::/7`, excluding the
/// unconditionally blocked AWS EC2 IMDS range `fd00:ec2::/32`).
#[must_use]
pub fn is_private_ip(ip: IpAddr) -> bool {
    if is_blocked_ip(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_private();
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Default system DNS resolver backed by `tokio::net::lookup_host`.
pub(super) struct SystemDnsResolver;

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
}

impl ValidatingDnsResolver {
    /// Creates a validating resolver backed by the OS DNS resolver.
    #[must_use]
    pub fn new(policy: DnsPolicy) -> Self {
        Self {
            inner: Arc::new(SystemDnsResolver),
            policy,
        }
    }

    /// Wraps a custom [`Resolve`] implementation (useful for testing).
    #[must_use]
    pub fn with_resolver(inner: Arc<dyn Resolve>, policy: DnsPolicy) -> Self {
        Self { inner, policy }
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
                if !policy.allows(ip) {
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

pub(crate) fn is_blocked_host(url: &Url) -> bool {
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
    if is_loopback_ip(ip) {
        HostClass::Loopback
    } else if is_private_ip(ip) {
        HostClass::Private
    } else {
        HostClass::Public
    }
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
