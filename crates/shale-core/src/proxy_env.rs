//! Classify `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` the way reqwest does
//! when the `system-proxy` feature is off, and fall back to the proxy set in
//! the OS network settings when no proxy variable is present.
//!
//! This module reads those environment variables and compares hostnames. It
//! does not open sockets, resolve DNS, or retain environment proxy URLs (they
//! can embed credentials). The OS settings come from a reader installed by the
//! desktop binary ([`install_os_proxy_reader`]), because querying them needs
//! platform APIs this crate must not depend on. In the environment path, IP and CIDR `NO_PROXY` entries are not interpreted: proxied
//! preflight only runs for domain hosts, and IP literals are rejected when the
//! URL is validated. Reqwest still applies its own matcher, including CIDR,
//! when it dials.

use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

/// Reads the current OS proxy settings, or `None` when no static proxy is set.
pub type OsProxyReader = fn() -> Option<OsProxySettings>;

static OS_PROXY_READER: OnceLock<OsProxyReader> = OnceLock::new();

/// Installs the process-wide OS proxy reader used by
/// [`SystemProxySnapshot::from_env`]. Returns `false` when one was already
/// installed; the first reader stays in place.
///
/// Until this is called only the environment variables are honored, so tests
/// and headless tools never depend on the host's network settings.
pub fn install_os_proxy_reader(reader: OsProxyReader) -> bool {
    OS_PROXY_READER.set(reader).is_ok()
}

/// Static HTTP/HTTPS proxy and bypass list from the OS network settings.
///
/// Endpoints that carry credentials are rejected at construction, so this type
/// is safe to log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsProxySettings {
    http: Option<OsProxyEndpoint>,
    https: Option<OsProxyEndpoint>,
    bypass: Vec<String>,
    bypass_simple_hostnames: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OsProxyEndpoint {
    url: String,
    host: String,
}

impl OsProxySettings {
    /// Builds settings from `host:port` endpoints and OS bypass patterns.
    ///
    /// `http` and `https` name the proxy used for targets of that scheme; both
    /// are contacted over plain HTTP, as the OS does. Returns `None` when
    /// neither endpoint is usable. `<local>` in `bypass` has the Windows
    /// meaning: hostnames without a dot skip the proxy.
    #[must_use]
    pub fn new<I, S>(
        http: Option<&str>,
        https: Option<&str>,
        bypass: I,
        bypass_simple_hostnames: bool,
    ) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut settings = Self {
            http: http.and_then(OsProxyEndpoint::parse),
            https: https.and_then(OsProxyEndpoint::parse),
            bypass: Vec::new(),
            bypass_simple_hostnames,
        };
        if settings.http.is_none() && settings.https.is_none() {
            return None;
        }
        for pattern in bypass {
            let pattern = pattern.as_ref().trim().to_ascii_lowercase();
            if pattern == "<local>" {
                settings.bypass_simple_hostnames = true;
            } else if !pattern.is_empty() {
                settings.bypass.push(pattern);
            }
        }
        Some(settings)
    }

    /// Parses the Windows `ProxyServer` and `ProxyOverride` registry values.
    ///
    /// `ProxyServer` is either one `host:port` for every scheme or a list such
    /// as `http=a:80;https=b:443`. SOCKS and FTP entries are ignored.
    #[must_use]
    pub fn from_windows_values(proxy_server: &str, proxy_override: &str) -> Option<Self> {
        let (mut http, mut https, mut every) = (None, None, None);
        for entry in proxy_server
            .split([';', ' '])
            .filter(|part| !part.is_empty())
        {
            match entry.split_once('=') {
                None => every = Some(entry),
                Some((scheme, endpoint)) if scheme.eq_ignore_ascii_case("http") => {
                    http = Some(endpoint);
                }
                Some((scheme, endpoint)) if scheme.eq_ignore_ascii_case("https") => {
                    https = Some(endpoint);
                }
                Some(_) => {}
            }
        }
        Self::new(
            http.or(every),
            https.or(every),
            proxy_override.split(';'),
            false,
        )
    }

    fn endpoint_for(&self, scheme: &str, host: &str) -> Option<&OsProxyEndpoint> {
        let endpoint = match scheme {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        }?;
        (!self.bypasses(host)).then_some(endpoint)
    }

    /// Applies the OS bypass rules: `*` globs, `.suffix`, CIDR blocks, and
    /// otherwise an exact host. Unlike `NO_PROXY`, a bare domain does not cover
    /// its subdomains.
    fn bypasses(&self, host: &str) -> bool {
        // An IPv6 literal has no dot either, but it is not a simple hostname.
        if self.bypass_simple_hostnames && !host.contains(['.', ':']) {
            return true;
        }
        let ip = host.parse::<IpAddr>().ok();
        self.bypass.iter().any(|pattern| {
            if pattern.contains('*') {
                glob_matches(pattern, host)
            } else if pattern.starts_with('.') {
                host.ends_with(pattern.as_str())
            } else {
                pattern == host || ip.is_some_and(|ip| cidr_contains(pattern, ip))
            }
        })
    }
}

impl OsProxyEndpoint {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let authority = raw
            .strip_prefix("http://")
            .unwrap_or(raw)
            .trim_end_matches('/');
        // Another scheme, a path, or credentials: not a plain HTTP proxy
        // endpoint. Credentials must not end up in `Debug` output.
        if authority.contains(['/', '@', '?', '#']) || authority.contains(char::is_whitespace) {
            return None;
        }
        let host = authority_host(authority);
        if host.is_empty() {
            return None;
        }
        Some(Self {
            url: format!("http://{authority}"),
            host: host.to_ascii_lowercase(),
        })
    }
}

/// Matches `pattern`, in which each `*` stands for any run of characters.
fn glob_matches(pattern: &str, host: &str) -> bool {
    let mut pieces: Vec<&str> = pattern.split('*').collect();
    let suffix = pieces.pop().unwrap_or("");
    let mut pieces = pieces.into_iter();
    let Some(mut rest) = host.strip_prefix(pieces.next().unwrap_or("")) else {
        return false;
    };
    for piece in pieces {
        let Some(found) = rest.find(piece) else {
            return false;
        };
        rest = &rest[found + piece.len()..];
    }
    rest.ends_with(suffix)
}

/// Returns `true` when `block` is a CIDR range containing `ip`. Accepts the
/// macOS shorthand that omits trailing octets, such as `169.254/16`.
fn cidr_contains(block: &str, ip: IpAddr) -> bool {
    let Some((network, prefix)) = block.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u32>() else {
        return false;
    };
    match ip {
        IpAddr::V4(ip) => {
            let missing_octets = 3usize.saturating_sub(network.matches('.').count());
            let network = format!("{network}{}", ".0".repeat(missing_octets));
            let (Ok(network), Some(shift)) = (
                network.parse::<std::net::Ipv4Addr>(),
                32u32.checked_sub(prefix),
            ) else {
                return false;
            };
            let mask = u32::MAX.checked_shl(shift).unwrap_or(0);
            u32::from(network) & mask == u32::from(ip) & mask
        }
        IpAddr::V6(ip) => {
            let (Ok(network), Some(shift)) = (
                network.parse::<std::net::Ipv6Addr>(),
                128u32.checked_sub(prefix),
            ) else {
                return false;
            };
            let mask = u128::MAX.checked_shl(shift).unwrap_or(0);
            u128::from(network) & mask == u128::from(ip) & mask
        }
    }
}

/// Proxy configuration captured when a client is built.
///
/// Bools record whether a usable environment proxy was configured; those URLs
/// are not stored. OS settings are kept because the client is configured from
/// this same snapshot, which keeps the dialed proxy and the SSRF preflight
/// decision from ever disagreeing.
#[derive(Clone, Debug)]
pub struct SystemProxySnapshot {
    http: bool,
    https: bool,
    no_proxy: NoProxy,
    os_proxy: Option<Arc<OsProxySettings>>,
}

impl SystemProxySnapshot {
    /// Reads `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` (and their lowercase
    /// forms). When `REQUEST_METHOD` is set, reqwest ignores env proxies.
    ///
    /// When no proxy variable is set, the OS network settings apply instead,
    /// if [`install_os_proxy_reader`] was called. `NO_PROXY` is honored either
    /// way, so `NO_PROXY=*` forces direct connections.
    #[must_use]
    pub fn from_env() -> Self {
        let cgi = std::env::var_os("REQUEST_METHOD").is_some();
        let http = first_set(&["HTTP_PROXY", "http_proxy"]);
        let https = first_set(&["HTTPS_PROXY", "https_proxy"]);
        let all = first_set(&["ALL_PROXY", "all_proxy"]);
        let no_proxy = first_set(&["NO_PROXY", "no_proxy"]);
        let env_unset = [&http, &https, &all]
            .iter()
            .all(|value| value.trim().is_empty());
        if env_unset
            && !cgi
            && let Some(settings) = OS_PROXY_READER.get().and_then(|read| read())
        {
            return Self::from_os_settings(settings, &no_proxy);
        }
        Self::from_values(&http, &https, &all, &no_proxy, cgi)
    }

    /// Builds a snapshot that routes through the OS proxy `settings`, minus
    /// hosts listed in the `no_proxy` value.
    #[must_use]
    pub fn from_os_settings(settings: OsProxySettings, no_proxy: &str) -> Self {
        Self {
            http: false,
            https: false,
            no_proxy: NoProxy::parse(no_proxy),
            os_proxy: Some(Arc::new(settings)),
        }
    }

    /// The OS settings in effect, or `None` when the environment decides.
    #[must_use]
    pub fn os_proxy(&self) -> Option<&OsProxySettings> {
        self.os_proxy.as_deref()
    }

    /// URL of the OS proxy that `scheme://host` must be sent through, or `None`
    /// for a direct connection. Always `None` when the environment decides.
    #[must_use]
    pub fn os_proxy_url(&self, scheme: &str, host: &str) -> Option<&str> {
        let host = normalize_host(host);
        let ip = host.parse::<IpAddr>().ok();
        let excluded = self.no_proxy.contains(&host)
            || ip.is_some_and(|ip| {
                let mut entries = self.no_proxy.domains.iter();
                entries.any(|entry| cidr_contains(entry, ip))
            });
        if excluded {
            return None;
        }
        self.os_proxy
            .as_ref()?
            .endpoint_for(scheme, &host)
            .map(|endpoint| endpoint.url.as_str())
    }

    /// Returns `true` when `host` is the OS proxy server itself.
    #[must_use]
    pub fn is_os_proxy_host(&self, host: &str) -> bool {
        let host = normalize_host(host);
        self.os_proxy.as_ref().is_some_and(|settings| {
            [&settings.http, &settings.https]
                .into_iter()
                .flatten()
                .any(|endpoint| endpoint.host == host)
        })
    }

    /// Builds a snapshot from already-read values.
    ///
    /// `cgi` matches reqwest disabling env proxies when `REQUEST_METHOD` is set.
    #[must_use]
    pub fn from_values(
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
                os_proxy: None,
            };
        }
        // An unusable scheme-specific value falls through to `ALL_PROXY`,
        // matching `parse_env_uri(specific).or(all)`.
        Self {
            http: proxy_value_usable(http_proxy) || proxy_value_usable(all_proxy),
            https: proxy_value_usable(https_proxy) || proxy_value_usable(all_proxy),
            no_proxy: NoProxy::parse(no_proxy),
            os_proxy: None,
        }
    }

    /// Returns `true` when reqwest would open `scheme://host` via a system proxy.
    #[must_use]
    pub fn intercepts(&self, scheme: &str, host: &str) -> bool {
        if self.os_proxy.is_some() {
            return self.os_proxy_url(scheme, host).is_some();
        }
        if self.no_proxy.contains(host) {
            return false;
        }
        match scheme {
            "http" => self.http,
            "https" => self.https,
            _ => false,
        }
    }
}

/// Lowercases `host` and drops IPv6 brackets.
fn normalize_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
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
    let Some((scheme, rest)) = val.split_once("://") else {
        return false;
    };
    if !matches!(
        scheme,
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    !authority_host(hostport).is_empty()
}

/// Host part of a `host[:port]` authority without IPv6 brackets.
fn authority_host(hostport: &str) -> &str {
    if let Some(stripped) = hostport.strip_prefix('[') {
        stripped.split_once(']').map(|(host, _)| host).unwrap_or("")
    } else {
        hostport
            .split_once(':')
            .map(|(host, _)| host)
            .unwrap_or(hostport)
    }
}

#[derive(Clone, Debug)]
struct NoProxy {
    domains: Vec<String>,
}

impl NoProxy {
    fn empty() -> Self {
        Self {
            domains: Vec::new(),
        }
    }

    fn parse(list: &str) -> Self {
        let domains = list
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        Self { domains }
    }

    fn contains(&self, host: &str) -> bool {
        domain_matches(&self.domains, host)
    }
}

/// Curl/`NO_PROXY` domain rules used by hyper-util: exact host, optional
/// leading dot, subdomain suffix, and a lone `*`. Comparison is ASCII
/// case-insensitive, matching `DomainMatcher::contains`.
fn domain_matches(domains: &[String], domain: &str) -> bool {
    let domain = domain.to_ascii_lowercase();
    let domain_len = domain.len();
    for candidate in domains {
        if candidate == &domain
            || candidate.strip_prefix('.') == Some(domain.as_str())
            || candidate == "*"
        {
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

    #[test]
    fn https_proxy_intercepts_https_only_and_honors_no_proxy() {
        let snap = SystemProxySnapshot::from_values(
            "",
            "http://proxy.internal:8080",
            "",
            "example.com",
            false,
        );
        assert!(snap.intercepts("https", "api.openai.com"));
        assert!(!snap.intercepts("http", "api.openai.com"));
        assert!(!snap.intercepts("https", "example.com"));
        assert!(!snap.intercepts("https", "www.example.com"));
        assert!(snap.intercepts("https", "notexample.com"));
    }

    #[test]
    fn uppercase_no_proxy_domain_matches_case_insensitively() {
        let snap =
            SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "Example.COM", false);
        assert!(!snap.intercepts("https", "example.com"));
        assert!(!snap.intercepts("https", "EXAMPLE.COM"));
        assert!(!snap.intercepts("https", "api.Example.com"));
        assert!(snap.intercepts("https", "example.org"));

        let dotted =
            SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", ".Example.COM", false);
        assert!(!dotted.intercepts("https", "example.com"));
        assert!(!dotted.intercepts("https", "A.Example.COM"));
        assert!(dotted.intercepts("https", "example.org"));
    }

    #[test]
    fn all_proxy_covers_both_schemes_and_star_disables_proxy() {
        let all = SystemProxySnapshot::from_values("", "", "http://127.0.0.1:9", "", false);
        assert!(all.intercepts("https", "rebind.example.com"));
        assert!(all.intercepts("http", "rebind.example.com"));

        let star = SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "*", false);
        assert!(!star.intercepts("https", "rebind.example.com"));
    }

    #[test]
    fn unusable_scheme_proxy_falls_through_to_all_and_cgi_disables() {
        let fell_through =
            SystemProxySnapshot::from_values("ftp://ignored", "", "http://127.0.0.1:9", "", false);
        assert!(fell_through.intercepts("http", "rebind.example.com"));
        assert!(fell_through.intercepts("https", "rebind.example.com"));

        let http_only =
            SystemProxySnapshot::from_values("http://127.0.0.1:9", "ftp://ignored", "", "", false);
        assert!(http_only.intercepts("http", "rebind.example.com"));
        assert!(!http_only.intercepts("https", "rebind.example.com"));

        let cgi = SystemProxySnapshot::from_values(
            "http://127.0.0.1:9",
            "http://127.0.0.1:9",
            "http://127.0.0.1:9",
            "",
            true,
        );
        assert!(!cgi.intercepts("https", "rebind.example.com"));
    }

    #[test]
    fn leading_dot_no_proxy_matches_the_domain_and_its_subdomains() {
        let snap =
            SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", ".example.com", false);
        assert!(!snap.intercepts("https", "example.com"));
        assert!(!snap.intercepts("https", "a.example.com"));
        assert!(snap.intercepts("https", "example.org"));
    }

    fn os_settings(bypass: &[&str]) -> OsProxySettings {
        OsProxySettings::new(
            Some("web.corp:8080"),
            Some("Secure.Corp:8443"),
            bypass,
            false,
        )
        .expect("usable endpoints")
    }

    #[test]
    fn os_proxy_selects_the_endpoint_by_target_scheme() {
        let snap = SystemProxySnapshot::from_os_settings(os_settings(&[]), "");
        assert_eq!(
            snap.os_proxy_url("http", "example.com"),
            Some("http://web.corp:8080")
        );
        assert_eq!(
            snap.os_proxy_url("https", "example.com"),
            Some("http://Secure.Corp:8443")
        );
        assert!(snap.intercepts("https", "example.com"));
        assert!(!snap.intercepts("ftp", "example.com"));
        assert!(snap.is_os_proxy_host("secure.corp"));
        assert!(!snap.is_os_proxy_host("example.com"));

        let https_only = OsProxySettings::new(None, Some("p:1"), [""; 0], false).expect("https");
        let https_only = SystemProxySnapshot::from_os_settings(https_only, "");
        assert!(https_only.intercepts("https", "example.com"));
        assert!(!https_only.intercepts("http", "example.com"));
    }

    #[test]
    fn os_bypass_patterns_and_no_proxy_both_force_direct_connections() {
        let settings = os_settings(&[
            "*.internal.corp",
            "exact.example",
            ".suffix.example",
            "10.*",
            "169.254/16",
            "192.168.4.0/22",
            "fd12::/16",
            "<local>",
        ]);
        let snap = SystemProxySnapshot::from_os_settings(settings, "env.example,172.16.0.0/12");
        for direct in [
            "a.internal.corp",
            "EXACT.example",
            "a.suffix.example",
            "10.1.2.3",
            "169.254.9.9",
            "192.168.7.255",
            "[fd12::1]",
            "intranet",
            "sub.env.example",
            "172.20.0.1",
        ] {
            assert!(!snap.intercepts("https", direct), "{direct} must be direct");
        }
        for proxied in [
            "internal.corp",
            "sub.exact.example",
            "notsuffix.example",
            "110.1.2.3",
            "192.168.8.0",
            "[fd13::1]",
            "172.32.0.1",
        ] {
            assert!(
                snap.intercepts("https", proxied),
                "{proxied} must be proxied"
            );
        }
        let star = SystemProxySnapshot::from_os_settings(os_settings(&[]), "*");
        assert!(!star.intercepts("https", "example.com"));
    }

    #[test]
    fn glob_and_cidr_edge_cases_do_not_overmatch() {
        assert!(glob_matches("*", "anything"));
        assert!(glob_matches("a*b*c", "a-b-b-c"));
        assert!(!glob_matches("a*b*c", "a-c"));
        // The suffix must not reuse characters consumed by the prefix.
        assert!(!glob_matches("aba*aba", "aba"));
        let ip = "8.8.8.8".parse().expect("ip");
        assert!(cidr_contains("0.0.0.0/0", ip));
        for malformed in ["8.8.8.8/33", "8.8.8.8/x", "8.8.8.8", "/8", "::/0"] {
            assert!(!cidr_contains(malformed, ip), "{malformed}");
        }
    }

    #[test]
    fn windows_registry_values_are_parsed() {
        let single = OsProxySettings::from_windows_values("proxy.corp:3128", "*.corp;<local>");
        let single = SystemProxySnapshot::from_os_settings(single.expect("single"), "");
        for scheme in ["http", "https"] {
            assert_eq!(
                single.os_proxy_url(scheme, "example.com"),
                Some("http://proxy.corp:3128")
            );
        }
        assert!(!single.intercepts("https", "wiki"));
        assert!(!single.intercepts("https", "wiki.corp"));

        // The `https=` entry names the proxy for https targets. The proxy
        // itself still speaks plain HTTP.
        let split = OsProxySettings::from_windows_values("http=a:80;https=b:443;socks=c:1080", "");
        let split = SystemProxySnapshot::from_os_settings(split.expect("split"), "");
        assert_eq!(split.os_proxy_url("http", "x.example"), Some("http://a:80"));
        assert_eq!(
            split.os_proxy_url("https", "x.example"),
            Some("http://b:443")
        );

        for unusable in ["", "socks=c:1080", "http=", "user:pass@proxy:80"] {
            assert_eq!(OsProxySettings::from_windows_values(unusable, ""), None);
        }
    }
}
