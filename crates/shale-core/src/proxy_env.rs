//! Classify `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` the way reqwest does
//! when the `system-proxy` feature is off.
//!
//! This module reads those environment variables and compares hostnames. It
//! does not open sockets, resolve DNS, or retain proxy URLs (they can embed
//! credentials), only their hosts. IP and CIDR `NO_PROXY` entries are not interpreted: proxied
//! preflight only runs for domain hosts, and IP literals are rejected when the
//! URL is validated. Reqwest still applies its own matcher, including CIDR,
//! when it dials.

/// Proxy environment captured when a client is built.
///
/// Holds the host of each usable proxy, without its scheme, port, or
/// credentials.
#[derive(Clone, Debug)]
pub struct SystemProxySnapshot {
    http: Option<String>,
    https: Option<String>,
    no_proxy: NoProxy,
}

impl SystemProxySnapshot {
    /// Reads `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` (and their lowercase
    /// forms). When `REQUEST_METHOD` is set, reqwest ignores env proxies.
    #[must_use]
    pub fn from_env() -> Self {
        let cgi = std::env::var_os("REQUEST_METHOD").is_some();
        Self::from_values(
            &first_set(&["HTTP_PROXY", "http_proxy"]),
            &first_set(&["HTTPS_PROXY", "https_proxy"]),
            &first_set(&["ALL_PROXY", "all_proxy"]),
            &first_set(&["NO_PROXY", "no_proxy"]),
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
                http: None,
                https: None,
                no_proxy: NoProxy::empty(),
            };
        }
        // An unusable scheme-specific value falls through to `ALL_PROXY`,
        // matching `parse_env_uri(specific).or(all)`.
        Self {
            http: proxy_host(http_proxy).or_else(|| proxy_host(all_proxy)),
            https: proxy_host(https_proxy).or_else(|| proxy_host(all_proxy)),
            no_proxy: NoProxy::parse(no_proxy),
        }
    }

    /// Returns `true` when reqwest would open `scheme://host` via a system proxy.
    #[must_use]
    pub fn intercepts(&self, scheme: &str, host: &str) -> bool {
        if self.no_proxy.contains(host) {
            return false;
        }
        match scheme {
            "http" => self.http.is_some(),
            "https" => self.https.is_some(),
            _ => false,
        }
    }

    /// Hosts of the configured proxies. The same host may appear twice.
    pub fn proxy_hosts(&self) -> impl Iterator<Item = &str> {
        self.http
            .as_deref()
            .into_iter()
            .chain(self.https.as_deref())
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

/// Returns the host of a proxy setting (`scheme://user:pass@host:port` or
/// `host:port`), or `None` when reqwest could not use the value as a proxy.
/// IPv6 literals are returned without brackets.
#[must_use]
pub fn proxy_host(val: &str) -> Option<String> {
    let val = val.trim();
    if val.is_empty() {
        return None;
    }
    if let Some(host) = proxy_url_host(val) {
        return Some(host.to_owned());
    }
    // Reqwest accepts schemeless proxy values (`host:port`). Do not prepend a
    // scheme when one is already present; `ftp://...` is not an HTTP proxy.
    if val.contains("://") {
        return None;
    }
    proxy_url_host(&format!("http://{val}")).map(str::to_owned)
}

fn proxy_url_host(val: &str) -> Option<&str> {
    let (scheme, rest) = val.split_once("://")?;
    if !matches!(
        scheme,
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        stripped.split_once(']').map(|(host, _)| host).unwrap_or("")
    } else {
        hostport
            .split_once(':')
            .map(|(host, _)| host)
            .unwrap_or(hostport)
    };
    (!host.is_empty()).then_some(host)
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

    #[test]
    fn leading_dot_no_proxy_matches_the_domain_and_its_subdomains() {
        let snap =
            SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", ".example.com", false);
        assert!(!snap.intercepts("https", "example.com"));
        assert!(!snap.intercepts("https", "a.example.com"));
        assert!(snap.intercepts("https", "example.org"));
    }
}
