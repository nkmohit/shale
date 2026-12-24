//! Classify `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` the way reqwest does
//! when the `system-proxy` feature is off, and fall back to the proxy set in
//! the OS network settings when no proxy variable is present.
//!
//! This module reads those environment variables and compares hostnames. It
//! does not open sockets, resolve DNS, or retain environment proxy URLs (they
//! can embed credentials), only their hosts. The OS settings come from a reader
//! installed by the desktop binary ([`install_os_proxy_reader`]), because
//! querying them needs platform APIs.
//!
//! For an environment proxy, IP and CIDR `NO_PROXY` entries are not
//! interpreted: proxied preflight only runs for domain hosts, and IP literals
//! are rejected when the URL is validated. Reqwest still applies its own
//! matcher, including CIDR, when it dials. For an OS proxy this module makes the
//! whole decision, so it does interpret them.

use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

use http::Uri;
use http::uri::{Authority, Scheme};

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
        let url = format!("http://{authority}");
        // Reqwest parses the value with both parsers and connects directly when
        // one of them fails. Such a value must not count as a proxy here, or a
        // direct connection would get the DNS exemption meant for the proxy.
        reqwest::Url::parse(&url).ok()?;
        let host = proxy_host(&url)?.to_ascii_lowercase();
        Some(Self { url, host })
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
/// Holds the host of each usable environment proxy, without its scheme, port,
/// or credentials. OS settings are kept whole because the client is configured
/// from this same snapshot, which keeps the dialed proxy and the SSRF preflight
/// decision from ever disagreeing.
#[derive(Clone, Debug)]
pub struct SystemProxySnapshot {
    http: ProxySetting,
    https: ProxySetting,
    no_proxy: NoProxy,
    os_proxy: Option<Arc<OsProxySettings>>,
}

/// What the environment says about the proxy for one target scheme.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ProxySetting {
    /// No variable is set, or the value is empty.
    Unset,
    /// Reqwest uses the proxy on this host.
    Host(String),
    /// A value is set, but reqwest cannot use it and connects directly.
    Rejected,
}

impl ProxySetting {
    fn parse(val: &str) -> Self {
        match proxy_host(val) {
            Some(host) => Self::Host(host),
            None if val.is_empty() => Self::Unset,
            None => Self::Rejected,
        }
    }

    /// Falls back to `ALL_PROXY` unless this value is usable, matching
    /// `parse_env_uri(specific).or(all)`. A rejected value stays visible when
    /// `ALL_PROXY` does not supply a proxy either.
    fn or(self, all: &Self) -> Self {
        match (self, all) {
            (Self::Host(host), _) => Self::Host(host),
            (Self::Rejected, Self::Unset) => Self::Rejected,
            (Self::Unset | Self::Rejected, all) => all.clone(),
        }
    }

    fn host(&self) -> Option<&str> {
        match self {
            Self::Host(host) => Some(host),
            Self::Unset | Self::Rejected => None,
        }
    }
}

impl SystemProxySnapshot {
    /// Reads `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` (and their lowercase
    /// forms). When `REQUEST_METHOD` is set, reqwest ignores env proxies.
    ///
    /// When no proxy variable is set, the OS network settings apply instead,
    /// if [`install_os_proxy_reader`] was called. `NO_PROXY` is honored either
    /// way, so `NO_PROXY=*` forces direct connections.
    ///
    /// The OS query can block, so call this from a blocking thread.
    #[must_use]
    pub fn from_env() -> Self {
        let cgi = std::env::var_os("REQUEST_METHOD").is_some();
        Self::from_vars(
            |name| std::env::var(name).ok(),
            cgi,
            || OS_PROXY_READER.get().and_then(|read| read()),
        )
    }

    fn from_vars(
        var: impl Fn(&str) -> Option<String>,
        cgi: bool,
        os_settings: impl FnOnce() -> Option<OsProxySettings>,
    ) -> Self {
        // The first variable that is set wins, even when it is empty.
        let first_set = |names: [&str; 2]| names.into_iter().find_map(&var).unwrap_or_default();
        let http = first_set(["HTTP_PROXY", "http_proxy"]);
        let https = first_set(["HTTPS_PROXY", "https_proxy"]);
        let all = first_set(["ALL_PROXY", "all_proxy"]);
        let no_proxy = first_set(["NO_PROXY", "no_proxy"]);
        // A value that reqwest rejects still counts as set. Falling back to the
        // OS proxy would hide the mistake and send traffic somewhere else.
        let env_unset = http.is_empty() && https.is_empty() && all.is_empty();
        if env_unset
            && !cgi
            && let Some(settings) = os_settings()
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
            http: ProxySetting::Unset,
            https: ProxySetting::Unset,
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
        let excluded = self.no_proxy.contains(&host)
            || host.parse::<IpAddr>().is_ok_and(|ip| {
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
                http: ProxySetting::Unset,
                https: ProxySetting::Unset,
                no_proxy: NoProxy::empty(),
                os_proxy: None,
            };
        }
        let all = ProxySetting::parse(all_proxy);
        Self {
            http: ProxySetting::parse(http_proxy).or(&all),
            https: ProxySetting::parse(https_proxy).or(&all),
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
        matches!(self.setting_for(scheme, host), ProxySetting::Host(_))
    }

    /// Returns `true` when a proxy is set for `scheme://host` but reqwest cannot
    /// use the value, so it connects directly. Never the case for an OS proxy,
    /// whose unusable entries are dropped when the settings are read.
    #[must_use]
    pub fn rejected_proxy_for(&self, scheme: &str, host: &str) -> bool {
        matches!(self.setting_for(scheme, host), ProxySetting::Rejected)
    }

    fn setting_for(&self, scheme: &str, host: &str) -> &ProxySetting {
        if self.no_proxy.contains(host) {
            return &ProxySetting::Unset;
        }
        match scheme {
            "http" => &self.http,
            "https" => &self.https,
            _ => &ProxySetting::Unset,
        }
    }

    /// Hosts of the configured proxies. The same host may appear twice.
    pub fn proxy_hosts(&self) -> impl Iterator<Item = &str> {
        let os_endpoints = self
            .os_proxy
            .iter()
            .flat_map(|settings| [&settings.http, &settings.https]);
        self.http.host().into_iter().chain(self.https.host()).chain(
            os_endpoints
                .flatten()
                .map(|endpoint| endpoint.host.as_str()),
        )
    }
}

/// Lowercases `host` and drops IPv6 brackets.
fn normalize_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// Returns the host of a proxy setting (`scheme://user:pass@host:port` or
/// `host:port`), or `None` when reqwest could not use the value as a proxy.
/// IPv6 literals are returned without brackets.
///
/// Mirrors `parse_env_uri` in hyper-util, which reqwest uses, with the same URI
/// parser. `http` and `https` match in any case, the SOCKS names only in
/// lowercase, and a value without a scheme means `http`. The value is not
/// trimmed, because reqwest does not trim it either.
#[must_use]
pub fn proxy_host(val: &str) -> Option<String> {
    let uri = val.parse::<Uri>().ok()?;
    if let Some(scheme) = uri.scheme() {
        let is_http = *scheme == Scheme::HTTP || *scheme == Scheme::HTTPS;
        let is_socks = matches!(scheme.as_str(), "socks4" | "socks4a" | "socks5" | "socks5h");
        if !is_http && !is_socks {
            return None;
        }
    }
    let authority = uri.authority()?;
    let host_port = match authority.as_str().split_once('@') {
        Some((_credentials, host_port)) => host_port.parse::<Authority>().ok()?,
        None => authority.clone(),
    };
    let host = host_port.host();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    Some(host.to_owned())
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
    fn proxy_hosts_omit_credentials_and_skip_unused_settings() {
        for (value, host) in [
            ("http://localhost:8080", Some("localhost")),
            ("proxy.internal:3128", Some("proxy.internal")),
            (
                "http://user:secret@proxy.internal:3128/",
                Some("proxy.internal"),
            ),
            ("http://[::1]:8080", Some("::1")),
            ("ftp://proxy.internal", None),
            ("", None),
        ] {
            assert_eq!(proxy_host(value).as_deref(), host, "{value}");
        }

        let snap = SystemProxySnapshot::from_values(
            "http://a.internal:1",
            "http://user:secret@b.internal:2",
            "http://unused.internal:3",
            "",
            false,
        );
        assert_eq!(
            snap.proxy_hosts().collect::<Vec<_>>(),
            ["a.internal", "b.internal"]
        );
        assert!(!format!("{snap:?}").contains("secret"));
    }

    /// Proxy settings and the host reqwest would connect to, or `None` when it
    /// ignores the value.
    const SETTINGS: &[(&str, Option<&str>)] = &[
        ("http://proxy.internal:3128", Some("proxy.internal")),
        ("HTTP://proxy.internal:3128", Some("proxy.internal")),
        ("https://proxy.internal", Some("proxy.internal")),
        ("hTTpS://proxy.internal", Some("proxy.internal")),
        ("socks4://proxy.internal:1080", Some("proxy.internal")),
        ("socks4a://proxy.internal:1080", Some("proxy.internal")),
        ("socks5://proxy.internal:1080", Some("proxy.internal")),
        ("socks5h://proxy.internal:1080", Some("proxy.internal")),
        // No scheme means `http`.
        ("proxy.internal", Some("proxy.internal")),
        ("proxy.internal:3128", Some("proxy.internal")),
        ("user:secret@proxy.internal:3128", Some("proxy.internal")),
        (
            "HTTP://us%40er:p%3Aw@proxy.internal/x?y",
            Some("proxy.internal"),
        ),
        ("HTTP://[::1]:3128", Some("::1")),
        // Reqwest compares the SOCKS names case-sensitively.
        ("SOCKS5://proxy.internal:1080", None),
        ("Socks5h://proxy.internal:1080", None),
        ("ftp://proxy.internal", None),
        // Not URIs. The parser does not trim, and a path needs a scheme.
        (" http://proxy.internal:3128", None),
        ("http://proxy.internal:3128\n", None),
        ("http://proxy internal:3128", None),
        ("proxy.internal:3128/", None),
        ("http://", None),
        ("http://user@", None),
        ("://proxy.internal", None),
        (" ", None),
    ];

    #[test]
    fn every_proxy_variable_reads_settings_like_reqwest() {
        for (variable, schemes) in [
            ("HTTP_PROXY", &["http"][..]),
            ("http_proxy", &["http"]),
            ("HTTPS_PROXY", &["https"]),
            ("https_proxy", &["https"]),
            ("ALL_PROXY", &["http", "https"]),
            ("all_proxy", &["http", "https"]),
        ] {
            for &(value, host) in SETTINGS {
                let snap = SystemProxySnapshot::from_vars(
                    |name| (name == variable).then(|| value.to_owned()),
                    false,
                    // Every one of these values counts as set, also a rejected one.
                    || panic!("{variable}={value:?} must keep the OS settings out"),
                );
                for scheme in ["http", "https"] {
                    let applies = schemes.contains(&scheme);
                    let context = format!("{variable}={value:?} for {scheme}");
                    assert_eq!(
                        snap.intercepts(scheme, "api.example.com"),
                        applies && host.is_some(),
                        "{context}"
                    );
                    assert_eq!(
                        snap.rejected_proxy_for(scheme, "api.example.com"),
                        applies && host.is_none(),
                        "{context}"
                    );
                }
                assert!(snap.proxy_hosts().all(|found| Some(found) == host));
            }
        }
    }

    #[test]
    fn rejected_setting_falls_back_to_all_proxy_and_honors_no_proxy() {
        for &(value, _) in SETTINGS.iter().filter(|(_, host)| host.is_none()) {
            let snap =
                SystemProxySnapshot::from_values("", value, "HTTP://all.internal:3128", "", false);
            assert!(snap.intercepts("https", "api.example.com"), "{value:?}");
            assert!(!snap.rejected_proxy_for("https", "api.example.com"));
            assert_eq!(
                snap.proxy_hosts().collect::<Vec<_>>(),
                ["all.internal", "all.internal"]
            );

            let snap = SystemProxySnapshot::from_values("", value, "", "example.com", false);
            assert!(!snap.rejected_proxy_for("https", "api.example.com"));
            assert!(snap.rejected_proxy_for("https", "example.org"));
        }

        // An empty value is not a proxy setting.
        let unset = SystemProxySnapshot::from_values("", "", "", "", false);
        assert!(!unset.rejected_proxy_for("https", "example.org"));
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
        assert!(!snap.rejected_proxy_for("https", "example.com"));
        assert_eq!(
            snap.proxy_hosts().collect::<Vec<_>>(),
            ["web.corp", "secure.corp"]
        );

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

    #[test]
    fn os_settings_apply_only_without_proxy_variables() {
        let read = |set: &[(&str, &str)], cgi| {
            SystemProxySnapshot::from_vars(
                |name| {
                    let found = set.iter().find(|(key, _)| *key == name);
                    found.map(|(_, value)| (*value).to_owned())
                },
                cgi,
                || Some(os_settings(&[])),
            )
        };
        assert!(read(&[], false).os_proxy().is_some());
        // An empty variable is not a proxy setting, and `NO_PROXY` alone only
        // narrows the OS proxy.
        let narrowed = read(&[("HTTPS_PROXY", ""), ("NO_PROXY", "example.com")], false);
        assert!(narrowed.intercepts("https", "example.org"));
        assert!(!narrowed.intercepts("https", "example.com"));

        assert!(read(&[], true).os_proxy().is_none());
        let env = read(&[("https_proxy", "http://env.corp:1")], false);
        assert!(env.os_proxy().is_none());
        assert_eq!(env.proxy_hosts().collect::<Vec<_>>(), ["env.corp"]);
    }

    /// An endpoint that reqwest cannot use would become a direct connection, so
    /// it must not be reported as a proxy either.
    #[test]
    fn unusable_os_endpoints_are_dropped() {
        for unusable in [
            "",
            "user:secret@proxy.corp:80",
            "socks5://proxy.corp:1080",
            "proxy.corp:99999",
            "proxy.corp:port",
            "proxy corp:80",
            "proxy.corp/path",
            ":8080",
        ] {
            assert_eq!(
                OsProxySettings::new(None, Some(unusable), [""; 0], false),
                None,
                "{unusable}"
            );
        }
        let ipv6 = OsProxySettings::new(None, Some("[::1]:8080"), [""; 0], false);
        let ipv6 = SystemProxySnapshot::from_os_settings(ipv6.expect("IPv6 endpoint"), "");
        assert_eq!(ipv6.proxy_hosts().collect::<Vec<_>>(), ["::1"]);
    }
}
