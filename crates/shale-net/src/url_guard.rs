//! Raw URL hygiene and hostname classification.

use std::net::IpAddr;

use reqwest::Url;

use crate::ip::{is_blocked_ip, is_loopback_ip, is_private_ip};

/// Returns `true` if `s` contains an ASCII control character (including `DEL`).
#[must_use]
pub fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Returns `true` if the authority of `raw` contains `@`, which marks embedded
/// credentials even when they are empty (`https://@host`) and the parsed URL
/// no longer shows them.
///
/// Scheme-relative references (`//user@host`) are covered because a redirect
/// `Location` may use them. They are recognized before looking for `://`, so a
/// later `://` in the path or query cannot hide the authority.
#[must_use]
pub fn authority_has_at(raw: &str) -> bool {
    let Some(rest) = raw
        .strip_prefix("//")
        .or_else(|| raw.split_once("://").map(|(_, rest)| rest))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.contains('@')
}

/// Lowercases `host` and drops trailing root dots.
fn normalize_host_name(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Removes the brackets [`Url::host_str`] keeps around IPv6 literals.
fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Returns `true` if `host` names a cloud instance metadata service.
#[must_use]
pub fn is_metadata_host_name(host: &str) -> bool {
    matches!(
        normalize_host_name(host).as_str(),
        "metadata.google.internal"
            | "metadata.goog"
            | "metadata.aws.internal"
            | "instance-data"
            | "169.254.169.254"
    )
}

/// Returns `true` if `host` is `localhost` or a `.localhost` subdomain.
#[must_use]
pub fn is_loopback_host_name(host: &str) -> bool {
    let norm = normalize_host_name(host);
    norm == "localhost" || norm.ends_with(".localhost")
}

/// Returns `true` if `host` clearly names something on this computer or its
/// network: a loopback name, a name without a dot, or a name in a domain that is
/// reserved for local use or commonly used that way and absent from public DNS.
#[must_use]
pub fn is_local_host_name(host: &str) -> bool {
    const LOCAL_DOMAINS: &[&str] = &[
        "local",
        "lan",
        "internal",
        "home.arpa",
        "localdomain",
        "home",
        "corp",
        "intranet",
        "private",
    ];
    let norm = normalize_host_name(host);
    !norm.contains('.')
        || is_loopback_host_name(&norm)
        || LOCAL_DOMAINS.iter().any(|domain| {
            norm.strip_suffix(domain)
                .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// Returns `true` if `url` has no host, or its host is a blocked IP literal
/// ([`is_blocked_ip`]) or metadata service name ([`is_metadata_host_name`]).
#[must_use]
pub fn is_blocked_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    // Parsing the text, not matching `Url::host`, also catches IP literals that
    // the URL parser leaves as opaque domains for non-HTTP schemes.
    if let Ok(ip) = strip_ipv6_brackets(host).parse::<IpAddr>() {
        return is_blocked_ip(ip);
    }
    is_metadata_host_name(host)
}

/// Returns `true` if `url`'s host is a loopback IP literal or loopback name.
#[must_use]
pub fn is_loopback_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if let Ok(ip) = strip_ipv6_brackets(host).parse::<IpAddr>() {
        return is_loopback_ip(ip);
    }
    is_loopback_host_name(host)
}

/// Returns `true` if `url`'s host is on the user's own network: a private IP
/// literal, a `.local` or `.lan` name, or a name without a dot. Loopback hosts
/// are not included, see [`is_loopback_host`].
///
/// Requests to such hosts never go through a proxy. Other names are public
/// here, even if they resolve to a private address.
#[must_use]
pub fn is_private_network_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if let Ok(ip) = strip_ipv6_brackets(host).parse::<IpAddr>() {
        return is_private_ip(ip);
    }
    let host = normalize_host_name(host);
    !is_loopback_host_name(&host)
        && (host.ends_with(".local") || host.ends_with(".lan") || !host.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_credentials_are_found_in_absolute_and_scheme_relative_urls() {
        for raw in [
            "https://user@host/path",
            "https://user:pass@host",
            "https://@host/",
            "//user@host/path",
            "//user@host/?next=https://example.com",
        ] {
            assert!(authority_has_at(raw), "expected credentials in {raw}");
        }
        for raw in [
            "https://host/@user",
            "https://host?to=a@b",
            "https://host#a@b",
            "//host/@user",
            "/path/user@host",
            "user@host",
        ] {
            assert!(!authority_has_at(raw), "unexpected credentials in {raw}");
        }
    }

    #[test]
    fn control_characters_are_detected() {
        for raw in ["a\0", "a\r\nb", "a\tb", "a\u{7f}"] {
            assert!(has_control_chars(raw));
        }
        assert!(!has_control_chars("https://example.com/caf\u{e9}"));
    }

    #[test]
    fn hosts_are_classified_across_literals_names_and_trailing_dots() {
        let parse = |raw: &str| Url::parse(raw).expect("valid URL");
        for raw in [
            "https://169.254.169.254/",
            "https://169.254.169.254./",
            "https://0xa9fea9fe/",
            "https://[fd00:ec2::254]/",
            "https://[::ffff:100.100.100.200]/",
            "https://METADATA.google.internal./",
            "https://metadata.goog/",
            "https://metadata.aws.internal/",
            "https://instance-data/",
            "custom://100.64.0.1/",
            "data:text/plain,x",
        ] {
            assert!(is_blocked_host(&parse(raw)), "expected {raw} blocked");
        }
        for raw in [
            "https://example.com/",
            "https://192.168.1.50/",
            "http://localhost/",
            "http://[::1]/",
        ] {
            assert!(!is_blocked_host(&parse(raw)), "expected {raw} not blocked");
        }
        for raw in [
            "http://127.0.0.2/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://LOCALHOST./",
            "http://dev.localhost/",
        ] {
            assert!(is_loopback_host(&parse(raw)), "expected {raw} loopback");
        }
        for raw in ["http://notlocalhost/", "http://localhost.example.com/"] {
            assert!(!is_loopback_host(&parse(raw)), "{raw} is not loopback");
        }
    }

    #[test]
    fn private_network_hosts_are_literals_and_local_names() {
        let parse = |raw: &str| Url::parse(raw).expect("valid URL");
        for raw in [
            "https://192.168.1.20/mcp",
            "https://10.0.0.5/",
            "https://[fd12::1]/",
            "https://nas/",
            "https://NAS.local./",
            "https://box.lan/",
        ] {
            assert!(is_private_network_host(&parse(raw)), "{raw}");
        }
        for raw in [
            "https://example.com/",
            "https://93.184.216.34/",
            "https://local.example.com/",
            "https://127.0.0.1/",
            "https://localhost/",
            "https://169.254.169.254/",
        ] {
            assert!(!is_private_network_host(&parse(raw)), "{raw}");
        }
    }
}
