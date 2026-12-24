//! Classify `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` the way reqwest does
//! when the `system-proxy` feature is off.
//!
//! This module reads those environment variables and compares hostnames. It
//! does not open sockets, resolve DNS, or retain proxy URLs (they can embed
//! credentials), only their hosts. IP and CIDR `NO_PROXY` entries are not interpreted: proxied
//! preflight only runs for domain hosts, and IP literals are rejected when the
//! URL is validated. Reqwest still applies its own matcher, including CIDR,
//! when it dials.

use http::Uri;
use http::uri::{Authority, Scheme};

/// Proxy environment captured when a client is built.
///
/// Holds the host of each usable proxy, without its scheme, port, or
/// credentials.
#[derive(Clone, Debug)]
pub struct SystemProxySnapshot {
    http: ProxySetting,
    https: ProxySetting,
    no_proxy: NoProxy,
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
    #[must_use]
    pub fn from_env() -> Self {
        let cgi = std::env::var_os("REQUEST_METHOD").is_some();
        Self::from_vars(|name| std::env::var(name).ok(), cgi)
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>, cgi: bool) -> Self {
        // The first variable that is set wins, even when it is empty.
        let first_set = |names: [&str; 2]| names.into_iter().find_map(&var).unwrap_or_default();
        Self::from_values(
            &first_set(["HTTP_PROXY", "http_proxy"]),
            &first_set(["HTTPS_PROXY", "https_proxy"]),
            &first_set(["ALL_PROXY", "all_proxy"]),
            &first_set(["NO_PROXY", "no_proxy"]),
            cgi,
        )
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
            };
        }
        let all = ProxySetting::parse(all_proxy);
        Self {
            http: ProxySetting::parse(http_proxy).or(&all),
            https: ProxySetting::parse(https_proxy).or(&all),
            no_proxy: NoProxy::parse(no_proxy),
        }
    }

    /// Returns `true` when reqwest would open `scheme://host` via a system proxy.
    #[must_use]
    pub fn intercepts(&self, scheme: &str, host: &str) -> bool {
        matches!(self.setting_for(scheme, host), ProxySetting::Host(_))
    }

    /// Returns `true` when a proxy is set for `scheme://host` but reqwest cannot
    /// use the value, so it connects directly.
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
        self.http.host().into_iter().chain(self.https.host())
    }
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
}
