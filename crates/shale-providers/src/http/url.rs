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

/// Default GA Azure OpenAI REST API version appended to deployment URLs when
/// `api-version` is omitted from the configured base URL.
pub(crate) const DEFAULT_AZURE_OPENAI_API_VERSION: &str = "2024-10-21";

/// Returns whether `host` is a strict subdomain of `suffix` with non-empty DNS
/// labels (rejecting bare apexes, missing dot boundaries, and empty labels).
fn is_subdomain_of(host: &str, suffix: &str) -> bool {
    host.strip_suffix(suffix)
        .and_then(|prefix| prefix.strip_suffix('.'))
        .is_some_and(|prefix| !prefix.is_empty() && prefix.split('.').all(|l| !l.is_empty()))
}

/// Returns whether `url` targets an Azure OpenAI resource endpoint
/// (`*.openai.azure.com` or `*.cognitiveservices.azure.com`).
///
/// Unrelated Azure hosts such as `models.inference.ai.azure.com` (GitHub
/// Models) and spoofing domains such as `evil-openai.azure.com` or
/// `fakeopenai.azure.com.evil.example` return `false`.
pub(crate) fn is_azure_openai_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    is_subdomain_of(&host, "openai.azure.com")
        || is_subdomain_of(&host, "cognitiveservices.azure.com")
}

/// Returns whether `raw` parses as an Azure OpenAI resource URL.
pub(crate) fn is_azure_openai_url(raw: &str) -> bool {
    Url::parse(raw.trim()).is_ok_and(|url| is_azure_openai_host(&url))
}

/// Returns whether `url`'s path begins with `/openai/deployments/<deployment>`.
pub(crate) fn is_azure_deployment_path(url: &Url) -> bool {
    let mut segments = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|seg| !seg.is_empty());
    matches!(
        (segments.next(), segments.next(), segments.next()),
        (Some(a), Some(b), Some(_))
            if a.eq_ignore_ascii_case("openai") && b.eq_ignore_ascii_case("deployments")
    )
}

fn is_valid_azure_api_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn has_only_valid_api_version_query(url: &Url) -> bool {
    if url.fragment().is_some() {
        return false;
    }
    let Some(query) = url.query() else {
        return false;
    };
    let Some((key, value)) = query.split_once('=') else {
        return false;
    };
    !value.contains('=')
        && !value.contains('&')
        && !value.contains(';')
        && key.eq_ignore_ascii_case("api-version")
        && is_valid_azure_api_version(value)
}

/// Appends [`DEFAULT_AZURE_OPENAI_API_VERSION`] to Azure OpenAI deployment
/// URLs (`/openai/deployments/<deployment>`) when no `api-version` query
/// parameter is already present. Leaves `/openai/v1` and non-Azure URLs
/// unchanged.
pub(crate) fn with_azure_api_version(url_str: String) -> String {
    let Ok(parsed) = Url::parse(&url_str) else {
        return url_str;
    };
    if !is_azure_openai_host(&parsed) || !is_azure_deployment_path(&parsed) {
        return url_str;
    }
    if parsed
        .query_pairs()
        .any(|(key, _)| key.eq_ignore_ascii_case("api-version"))
    {
        return url_str;
    }
    let sep = if parsed.query().is_some() { '&' } else { '?' };
    format!("{url_str}{sep}api-version={DEFAULT_AZURE_OPENAI_API_VERSION}")
}

/// Returns whether `trimmed` begins with an ASCII case-insensitive `http://` or
/// `https://` scheme prefix followed by a non-empty authority that does not
/// start with `/` or `\`.
///
/// WHATWG `Url::parse` silently repairs malformed HTTP(S) URLs such as
/// `https:/host`, `https:\host`, `https:\\host`, `https:host`, `https:///host`,
/// and `https://\host`, which would otherwise bypass `authority_has_at` or
/// diverge between `validate_base_url` and `http_origin`.
fn has_explicit_http_authority(trimmed: &str) -> bool {
    let rest = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        trimmed.get(7..)
    } else if trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        trimmed.get(8..)
    } else {
        return false;
    };
    rest.is_some_and(|rest| !rest.is_empty() && !rest.starts_with(['/', '\\']))
}

/// Returns whether a parsed URL domain host has no empty labels (allowing at
/// most a single trailing FQDN root dot).
fn is_valid_domain_host(domain: &str) -> bool {
    let stripped = domain.strip_suffix('.').unwrap_or(domain);
    !stripped.is_empty() && !stripped.split('.').any(str::is_empty)
}

/// Validates and normalizes a provider base URL.
///
/// Rules: must parse; no control characters; explicit `http://`/`https://`
/// authority with valid host labels; no embedded credentials or fragment; no
/// query string (except a single valid `api-version` parameter on Azure OpenAI
/// endpoints); no link-local, unspecified, CGNAT, reserved, transition,
/// multicast, or cloud metadata addresses; plain `http://` is only allowed for
/// loopback hosts, or for private-network LAN hosts on local providers (Ollama
/// / LM Studio). All non-loopback custom endpoints require `https://`.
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
    if !has_explicit_http_authority(candidate) {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL must start with http:// or https:// followed by a host"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() || authority_has_at(candidate) {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL must not embed credentials; store the key in the keychain"
        )));
    }
    if url.fragment().is_some() {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL must not contain a query string or fragment"
        )));
    }
    if url.query().is_some() {
        let allow_azure_api_version =
            matches!(kind, ProviderKind::OpenAiCompatible | ProviderKind::OpenAi)
                && is_azure_openai_host(&url)
                && has_only_valid_api_version_query(&url);
        if !allow_azure_api_version {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: base URL must not contain a query string or fragment"
            )));
        }
    }
    match url.host() {
        None => {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: base URL has no host"
            )));
        }
        Some(url::Host::Domain(domain)) if !is_valid_domain_host(domain) => {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: base URL has an invalid host"
            )));
        }
        Some(url::Host::Domain(_) | url::Host::Ipv4(_) | url::Host::Ipv6(_)) => {}
    }
    if !url.origin().is_tuple() {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: base URL has an invalid origin"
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
    let normalized = match candidate.split_once('?') {
        Some((path, query)) => format!("{}?{query}", path.trim_end_matches('/')),
        None => candidate.trim_end_matches('/').to_owned(),
    };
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

/// Returns the canonical tuple origin of an `http` or `https` URL, rejecting
/// control characters, embedded credentials, and malformed or non-HTTP(S) URLs.
fn http_origin(raw: &str) -> Option<url::Origin> {
    if has_control_chars(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if !has_explicit_http_authority(trimmed) || authority_has_at(trimmed) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    match parsed.host()? {
        url::Host::Domain(domain) if !is_valid_domain_host(domain) => return None,
        url::Host::Domain(_) | url::Host::Ipv4(_) | url::Host::Ipv6(_) => {}
    }
    let origin = parsed.origin();
    origin.is_tuple().then_some(origin)
}

/// Returns the canonical origin (`scheme://host[:port]`) of an `http`/`https`
/// base URL, or `None` if it is empty, malformed, uses another scheme, or
/// contains control characters or embedded credentials.
#[must_use]
pub fn canonical_origin(raw: &str) -> Option<String> {
    http_origin(raw).map(|origin| origin.ascii_serialization())
}

/// Returns whether two `http`/`https` base URLs share the same canonical origin
/// (scheme, normalized host, and effective port).
#[must_use]
pub fn is_same_origin(a: &str, b: &str) -> bool {
    let Some(origin_a) = http_origin(a) else {
        return false;
    };
    http_origin(b) == Some(origin_a)
}

/// Joins a base URL and a path segment with exactly one `/`, preserving any
/// query string on `base`.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    match base.split_once('?') {
        Some((prefix, query)) => format!(
            "{}/{}?{query}",
            prefix.trim_end_matches('/'),
            path.trim_start_matches('/')
        ),
        None => format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        ),
    }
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
