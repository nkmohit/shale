//! Decide when a request would be sent through a proxy, and resolve the target
//! host before that happens.
//!
//! Reqwest's connect-time [`Resolve`](reqwest::dns::Resolve) implementation runs
//! only for the socket it opens. With `HTTP_PROXY`, `HTTPS_PROXY`, or
//! `ALL_PROXY` set, that socket is the proxy, and the proxy resolves the target
//! hostname. [`DnsProxyGuard::preflight`] closes that gap by running the same
//! validating resolver against the target before the request is sent.
//!
//! The snapshot matches reqwest's env-proxy matcher (`hyper-util`
//! `Matcher::from_system`) for a build **without** the `system-proxy` feature:
//! only environment variables are consulted, and `REQUEST_METHOD` (CGI) disables
//! them. A direct connection (no proxy, or a `NO_PROXY` hit) is left to
//! connect-time validation, which pins the addresses reqwest actually dials.
//! Preflight accepts a time-of-check/time-of-use window because the proxy
//! resolves the name again.

use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use reqwest::Url;
use reqwest::dns::{Name, Resolve};

/// How [`DnsProxyGuard`] decides whether the target hostname must be resolved
/// before the request is handed to reqwest.
#[derive(Clone, Debug)]
pub(crate) enum ProxyCheck {
    /// Client was built with `.no_proxy()`. Connect-time DNS validation applies.
    Never,
    /// Honor the process proxy environment captured at client construction.
    System(SystemProxySnapshot),
    /// An explicit proxy is installed. Every domain target is resolved first.
    Always,
}

/// Proxy environment captured when a client is built.
///
/// Bools record whether a usable proxy was configured. Proxy URLs are not
/// stored: they can embed credentials.
#[derive(Clone, Debug)]
pub(crate) struct SystemProxySnapshot {
    http: bool,
    https: bool,
    no_proxy: NoProxy,
}

impl SystemProxySnapshot {
    /// Reads `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` (and their lowercase
    /// forms). When `REQUEST_METHOD` is set, reqwest ignores env proxies.
    pub(crate) fn from_env() -> Self {
        let cgi = std::env::var_os("REQUEST_METHOD").is_some();
        Self::from_values(
            &first_set(&["HTTP_PROXY", "http_proxy"]),
            &first_set(&["HTTPS_PROXY", "https_proxy"]),
            &first_set(&["ALL_PROXY", "all_proxy"]),
            &first_set(&["NO_PROXY", "no_proxy"]),
            cgi,
        )
    }

    pub(crate) fn from_values(
        http_proxy: &str,
        https_proxy: &str,
        all_proxy: &str,
        no_proxy: &str,
        cgi: bool,
    ) -> Self {
        if cgi {
            return Self {
                http: false,
                https: false,
                no_proxy: NoProxy::empty(),
            };
        }
        // An unusable scheme-specific value falls through to `ALL_PROXY`,
        // matching `parse_env_uri(specific).or(all)`.
        Self {
            http: proxy_value_usable(http_proxy) || proxy_value_usable(all_proxy),
            https: proxy_value_usable(https_proxy) || proxy_value_usable(all_proxy),
            no_proxy: NoProxy::parse(no_proxy),
        }
    }

    /// Returns `true` when reqwest would open this URL via a system proxy.
    pub(crate) fn intercepts(&self, url: &Url) -> bool {
        let Some(host) = host_for_no_proxy(url) else {
            return false;
        };
        if self.no_proxy.contains(&host) {
            return false;
        }
        match url.scheme() {
            "http" => self.http,
            "https" => self.https,
            _ => false,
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
    /// # Errors
    /// Returns the resolver error text when the name is missing, empty, or
    /// fails the validating resolver (blocked, disallowed, or unresolvable).
    pub(crate) async fn preflight(&self, url: &Url) -> Result<(), String> {
        let Some(host) = url.domain() else {
            return Ok(());
        };
        if !self.must_preflight(url) {
            return Ok(());
        }
        let name = Name::from_str(host).map_err(|err| err.to_string())?;
        let addrs = self
            .resolver
            .resolve(name)
            .await
            .map_err(|err| err.to_string())?;
        // The validating resolver checks addresses before returning. Drain the
        // list so a lazy implementation cannot skip that work.
        for _addr in addrs {}
        Ok(())
    }

    fn must_preflight(&self, url: &Url) -> bool {
        match &self.check {
            ProxyCheck::Never => false,
            ProxyCheck::Always => true,
            ProxyCheck::System(snapshot) => snapshot.intercepts(url),
        }
    }
}

fn first_set(names: &[&str]) -> String {
    for name in names {
        if let Ok(value) = std::env::var(name) {
            return value;
        }
    }
    String::new()
}

fn proxy_value_usable(val: &str) -> bool {
    let val = val.trim();
    if val.is_empty() {
        return false;
    }
    if proxy_url_usable(val) {
        return true;
    }
    // Reqwest accepts schemeless proxy values (`host:port`). Do not prepend a
    // scheme when one is already present; `ftp://...` is not an HTTP proxy.
    if val.contains("://") {
        return false;
    }
    proxy_url_usable(&format!("http://{val}"))
}

fn proxy_url_usable(val: &str) -> bool {
    let Ok(url) = Url::parse(val) else {
        return false;
    };
    let scheme_ok = matches!(
        url.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    );
    scheme_ok && url.has_host()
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

#[derive(Clone, Debug)]
struct NoProxy {
    ips: Vec<IpPattern>,
    domains: Vec<String>,
}

#[derive(Clone, Debug)]
enum IpPattern {
    Addr(IpAddr),
    Net { addr: IpAddr, prefix: u8 },
}

impl NoProxy {
    fn empty() -> Self {
        Self {
            ips: Vec::new(),
            domains: Vec::new(),
        }
    }

    fn parse(list: &str) -> Self {
        let mut ips = Vec::new();
        let mut domains = Vec::new();
        for part in list.split(',').map(str::trim) {
            if part.is_empty() {
                continue;
            }
            let ip_token = part.trim_start_matches('[').trim_end_matches(']');
            if let Some(pattern) = parse_ip_pattern(ip_token) {
                ips.push(pattern);
            } else {
                domains.push(part.to_owned());
            }
        }
        Self { ips, domains }
    }

    fn contains(&self, host: &str) -> bool {
        match host.parse::<IpAddr>() {
            Ok(ip) => self.ips.iter().any(|pattern| pattern.contains(ip)),
            Err(_) => domain_matches(&self.domains, host),
        }
    }
}

fn parse_ip_pattern(token: &str) -> Option<IpPattern> {
    if let Some((addr_str, prefix_str)) = token.split_once('/') {
        let addr: IpAddr = addr_str.parse().ok()?;
        let prefix: u8 = prefix_str.parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        if prefix > max {
            return None;
        }
        return Some(IpPattern::Net { addr, prefix });
    }
    token.parse().ok().map(IpPattern::Addr)
}

impl IpPattern {
    fn contains(&self, addr: IpAddr) -> bool {
        match self {
            Self::Addr(expected) => *expected == addr,
            Self::Net { addr: net, prefix } => ip_in_prefix(addr, *net, *prefix),
        }
    }
}

fn ip_in_prefix(addr: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (addr, net) {
        (IpAddr::V4(addr), IpAddr::V4(net)) => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            (u32::from(addr) & mask) == (u32::from(net) & mask)
        }
        (IpAddr::V6(addr), IpAddr::V6(net)) => {
            let shift = 128 - u32::from(prefix);
            let mask = if prefix == 0 { 0 } else { u128::MAX << shift };
            (u128::from(addr) & mask) == (u128::from(net) & mask)
        }
        _ => false,
    }
}

/// Curl/`NO_PROXY` domain rules used by hyper-util: exact host, optional
/// leading dot, subdomain suffix, and a lone `*`.
fn domain_matches(domains: &[String], domain: &str) -> bool {
    let domain_len = domain.len();
    for candidate in domains {
        if candidate == domain || candidate.strip_prefix('.') == Some(domain) || candidate == "*" {
            return true;
        }
        let Some(boundary) = domain_len.checked_sub(candidate.len() + 1) else {
            continue;
        };
        if domain.ends_with(candidate.as_str())
            && (candidate.starts_with('.') || domain.as_bytes().get(boundary) == Some(&b'.'))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("test url")
    }

    #[test]
    fn https_proxy_intercepts_https_only_and_honors_no_proxy() {
        let snap = SystemProxySnapshot::from_values(
            "",
            "http://proxy.internal:8080",
            "",
            "example.com, 10.0.0.0/8",
            false,
        );
        assert!(snap.intercepts(&url("https://api.openai.com/v1")));
        assert!(!snap.intercepts(&url("http://api.openai.com/v1")));
        assert!(!snap.intercepts(&url("https://example.com/mcp")));
        assert!(!snap.intercepts(&url("https://www.example.com/mcp")));
        assert!(snap.intercepts(&url("https://notexample.com/mcp")));
        assert!(!snap.intercepts(&url("https://10.1.2.3/latest")));
        assert!(snap.intercepts(&url("https://11.0.0.1/latest")));
    }

    #[test]
    fn all_proxy_covers_both_schemes_and_star_disables_proxy() {
        let all = SystemProxySnapshot::from_values("", "", "http://127.0.0.1:9", "", false);
        assert!(all.intercepts(&url("https://rebind.example.com/v1")));
        assert!(all.intercepts(&url("http://rebind.example.com/v1")));

        let star = SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "*", false);
        assert!(!star.intercepts(&url("https://rebind.example.com/v1")));
    }

    #[test]
    fn unusable_scheme_proxy_falls_through_to_all_and_cgi_disables() {
        let fell_through =
            SystemProxySnapshot::from_values("ftp://ignored", "", "http://127.0.0.1:9", "", false);
        assert!(fell_through.intercepts(&url("http://rebind.example.com/v1")));
        assert!(fell_through.intercepts(&url("https://rebind.example.com/v1")));

        let http_only =
            SystemProxySnapshot::from_values("http://127.0.0.1:9", "ftp://ignored", "", "", false);
        assert!(http_only.intercepts(&url("http://rebind.example.com/v1")));
        assert!(!http_only.intercepts(&url("https://rebind.example.com/v1")));

        let cgi = SystemProxySnapshot::from_values(
            "http://127.0.0.1:9",
            "http://127.0.0.1:9",
            "http://127.0.0.1:9",
            "",
            true,
        );
        assert!(!cgi.intercepts(&url("https://rebind.example.com/v1")));
    }

    #[test]
    fn leading_dot_no_proxy_matches_the_domain_and_its_subdomains() {
        let snap =
            SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", ".example.com", false);
        assert!(!snap.intercepts(&url("https://example.com/v1")));
        assert!(!snap.intercepts(&url("https://a.example.com/v1")));
        assert!(snap.intercepts(&url("https://example.org/v1")));
    }
}
