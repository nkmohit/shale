//! Classify `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` the way reqwest does
//! when the `system-proxy` feature is off.
//!
//! This module interprets values that the caller looks up and compares
//! hostnames. It does not read the process environment, open sockets, resolve DNS, or retain proxy URLs (they can embed
//! credentials). IP and CIDR `NO_PROXY` entries are not interpreted: proxied
//! preflight only runs for domain hosts, and IP literals are rejected when the
//! URL is validated. Reqwest still applies its own matcher, including CIDR,
//! when it dials.

use std::ffi::OsString;

/// Proxy environment captured when a client is built.
///
/// Bools record whether a usable proxy was configured. Proxy URLs are not
/// stored.
#[derive(Clone, Debug)]
pub struct SystemProxySnapshot {
    http: bool,
    https: bool,
    no_proxy: NoProxy,
}

impl SystemProxySnapshot {
    /// Looks up `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` (and their lowercase
    /// forms). When `REQUEST_METHOD` is set, reqwest ignores env proxies.
    ///
    /// `shale-core` never touches the process environment, so the crate that
    /// builds the reqwest client passes `std::env::var_os`. Taking the snapshot
    /// there keeps it in step with the environment reqwest reads at that moment.
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        let cgi = lookup("REQUEST_METHOD").is_some();
        Self::from_values(
            &first_set(&lookup, &["HTTP_PROXY", "http_proxy"]),
            &first_set(&lookup, &["HTTPS_PROXY", "https_proxy"]),
            &first_set(&lookup, &["ALL_PROXY", "all_proxy"]),
            &first_set(&lookup, &["NO_PROXY", "no_proxy"]),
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

    /// Returns `true` when reqwest would open `scheme://host` via a system proxy.
    #[must_use]
    pub fn intercepts(&self, scheme: &str, host: &str) -> bool {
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

/// Returns the first set value that is valid Unicode, or an empty string.
fn first_set(lookup: impl Fn(&str) -> Option<OsString>, names: &[&str]) -> String {
    names
        .iter()
        .find_map(|name| lookup(name)?.into_string().ok())
        .unwrap_or_default()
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
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        stripped.split_once(']').map(|(host, _)| host).unwrap_or("")
    } else {
        hostport
            .split_once(':')
            .map(|(host, _)| host)
            .unwrap_or(hostport)
    };
    !host.is_empty()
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
    fn lookup_prefers_uppercase_names_and_honors_cgi() {
        let lookup = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };

        // The unusable uppercase value wins, so the lowercase one is not read.
        let uppercase = SystemProxySnapshot::from_lookup(lookup(&[
            ("HTTPS_PROXY", "ftp://ignored"),
            ("https_proxy", "http://127.0.0.1:9"),
        ]));
        assert!(!uppercase.intercepts("https", "example.com"));

        let lowercase = SystemProxySnapshot::from_lookup(lookup(&[
            ("https_proxy", "http://127.0.0.1:9"),
            ("no_proxy", "example.org"),
        ]));
        assert!(lowercase.intercepts("https", "example.com"));
        assert!(!lowercase.intercepts("https", "example.org"));
        assert!(!lowercase.intercepts("http", "example.com"));

        let cgi = SystemProxySnapshot::from_lookup(lookup(&[
            ("REQUEST_METHOD", "GET"),
            ("ALL_PROXY", "http://127.0.0.1:9"),
        ]));
        assert!(!cgi.intercepts("https", "example.com"));

        let unset = SystemProxySnapshot::from_lookup(|_| None);
        assert!(!unset.intercepts("https", "example.com"));
    }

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
}
