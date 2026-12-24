//! Checks and builds base URLs.

use shale_core::provider::ProviderKind;
use shale_net::{
    DnsPolicy, authority_has_at, has_control_chars, is_blocked_host, is_loopback_host,
    is_private_network_host,
};
use url::Url;

use crate::error::ProviderError;

/// Classification of a validated base URL host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostClass {
    Loopback,
    Private,
    Public,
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

pub(crate) fn classify_host(url: &Url) -> HostClass {
    if is_loopback_host(url) {
        HostClass::Loopback
    } else if is_private_network_host(url) {
        HostClass::Private
    } else {
        HostClass::Public
    }
}

/// Returns whether `raw` points at this computer or the local network, by the
/// same host rules that the chat clients use. Anything unclear counts as hosted.
#[must_use]
pub fn is_local_network_url(raw: &str) -> bool {
    Url::parse(raw.trim()).is_ok_and(|url| {
        matches!(
            classify_host(&url),
            HostClass::Loopback | HostClass::Private
        )
    })
}

/// Like [`is_local_network_url`], but accepts names only when they always mean
/// this computer. Other local names can resolve to a public address.
pub(crate) fn is_local_address(raw: &str) -> bool {
    Url::parse(raw.trim()).is_ok_and(|url| match classify_host(&url) {
        HostClass::Loopback => true,
        HostClass::Private => !matches!(url.host(), Some(url::Host::Domain(_))),
        _ => false,
    })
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

/// Whether this provider base URL points to a program on this machine. That
/// program may still pass requests on, as a LiteLLM gateway does. An empty `raw`
/// means the provider's default URL. Invalid URLs return `false`, as do LAN
/// hosts, which are a different machine even for Ollama and LM Studio.
#[must_use]
pub fn is_loopback_base_url(kind: ProviderKind, raw: &str) -> bool {
    validate_base_url(kind, raw, false).is_ok_and(|base| base.host_class == HostClass::Loopback)
}

/// Joins a base URL and a path segment with exactly one `/`.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// Whether a URL path segment names an API version (`v1`, `v1beta`, `v0`, ...).
pub(crate) fn is_api_version_segment(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    rest.starts_with(|c: char| c.is_ascii_digit())
        && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
}

/// Appends `version` to a validated `base` whose path does not already end in
/// an API version segment, so `https://host` and `https://host/anthropic` work
/// like `https://host/v1` and `https://host/anthropic/v1`.
///
/// Only the last segment counts: gateways may carry their own version earlier
/// in the path (`https://gateway.example/v1/<account>/anthropic`).
pub(crate) fn with_api_version(base: &str, version: &str) -> String {
    let base = base.trim_end_matches('/');
    let is_versioned = Url::parse(base).is_ok_and(|url| {
        url.path_segments()
            .and_then(|mut segments| segments.next_back())
            .is_some_and(is_api_version_segment)
    });
    if is_versioned {
        base.to_owned()
    } else {
        join_url(base, version)
    }
}
