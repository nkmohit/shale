//! Checks imported addresses and gives each its own keychain account.

use std::net::IpAddr;

use shale_core::ids::ProviderId;
use shale_core::provider::ProviderKind;
use shale_net::{authority_has_at, has_control_chars, is_blocked_host, is_loopback_ip};
use url::Url;

use crate::error::ProviderError;
use crate::http::validate_base_url;
use crate::presets::ProviderPreset;
use crate::updater::sha256_hex;

use super::security::contains_placeholder;

/// Prefix of keychain accounts that belong to one imported base URL.
const ENDPOINT_ACCOUNT_PREFIX: &str = "endpoint:";

/// Returns `true` if `account` belongs to a single imported base URL instead of a built-in
/// provider. Such an entry must only use the key saved for it, never one from the
/// environment, because `OPENAI_API_KEY` and similar variables belong to the provider's
/// own address.
#[must_use]
pub fn is_endpoint_keychain_account(account: &str) -> bool {
    account.starts_with(ENDPOINT_ACCOUNT_PREFIX)
}

/// Normalizes a base URL for comparison: host case, default port, trailing slashes, the two
/// spellings of loopback, and the API version that is often left out for a cloud provider.
fn endpoint_identity(base_url: &str) -> String {
    let Ok(mut url) = Url::parse(base_url.trim()) else {
        return base_url.trim().to_owned();
    };
    // Presets are written with `127.0.0.1`, but config files often say `localhost`.
    if url.host_str() == Some("localhost") {
        // A failure keeps the name, which only makes the comparison stricter.
        let _ = url.set_host(Some("127.0.0.1"));
    }
    let origin = url.origin();
    let path = url.path().trim_end_matches('/');
    // `https://api.anthropic.com` and `https://api.anthropic.com/v1` are one endpoint.
    let default_url = ProviderKind::ALL
        .iter()
        .filter(|kind| path.is_empty() && !kind.is_local())
        .filter_map(|kind| Url::parse(kind.default_base_url()).ok())
        .find(|default_url| default_url.origin() == origin);
    let path = default_url.as_ref().map_or(path, |url| url.path());
    format!("{}{path}", origin.ascii_serialization())
}

/// Returns `true` if two base URLs are the same address, so that one key fits both.
#[must_use]
pub fn is_same_endpoint(first: &str, second: &str) -> bool {
    endpoint_identity(first) == endpoint_identity(second)
}

/// Keychain account that belongs to `base_url` alone, for a provider of `kind`.
fn endpoint_keychain_account(kind: ProviderKind, base_url: &str) -> String {
    let kind_slug = kind
        .default_keychain_account()
        .trim_start_matches("provider:");
    format!(
        "{ENDPOINT_ACCOUNT_PREFIX}{kind_slug}:{}",
        sha256_hex(endpoint_identity(base_url).as_bytes())
    )
}

/// Keychain account that only the provider `id` uses. An import takes it when the usual
/// account already holds a key, because that key may belong to another address.
#[must_use]
pub fn own_endpoint_keychain_account(kind: ProviderKind, id: ProviderId) -> String {
    let kind_slug = kind
        .default_keychain_account()
        .trim_start_matches("provider:");
    format!("{ENDPOINT_ACCOUNT_PREFIX}{kind_slug}:{id}")
}

/// Selects the keychain account for an imported provider entry.
///
/// A key belongs to one endpoint. `built_in` is the `(account, base URL)` of the matching
/// built-in provider, and its account is used only when the entry has that same base URL.
/// Any other URL gets an account derived from the URL itself, so that a stored key is never
/// sent to a different address and an imported key never replaces a built-in one.
pub(super) fn keychain_account_for_endpoint(
    kind: ProviderKind,
    built_in: Option<(&str, &str)>,
    base_url: &str,
) -> String {
    match built_in {
        Some((account, built_in_url)) if is_same_endpoint(built_in_url, base_url) => {
            account.to_owned()
        }
        _ => endpoint_keychain_account(kind, base_url),
    }
}

/// Validates an imported provider base URL. Like an MCP `url`, it cannot be used while it
/// still contains a placeholder.
pub(super) fn validate_imported_base_url(
    kind: ProviderKind,
    raw: &str,
) -> Result<String, ProviderError> {
    if contains_placeholder(raw) {
        return Err(ProviderError::InvalidConfig(
            "the base URL contains an unresolved placeholder; add this provider in Shale settings with its real URL"
                .to_owned(),
        ));
    }
    Ok(validate_base_url(kind, raw, false)?.url)
}

/// Fails for an entry without a base URL if the address of its preset is only a template, such
/// as `https://your-resource.openai.azure.com/openai/v1`. Its key must not be sent there.
pub(super) fn require_real_base_url(
    preset: Option<&ProviderPreset>,
    field: &str,
) -> Result<(), ProviderError> {
    match preset {
        Some(preset) if preset.url_is_template => Err(ProviderError::InvalidConfig(format!(
            "{} needs the address of your own account, but the entry has no `{field}`; add this provider in Shale settings with its URL",
            preset.display_name
        ))),
        _ => Ok(()),
    }
}

/// Whether an imported URL may use plain `http://`.
///
/// Accepts only the exact name `localhost`, not the `.localhost` subdomains that
/// [`shale_net::is_loopback_host`] allows for servers the user adds by hand.
pub(super) fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_loopback_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_loopback_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Validates an imported MCP HTTP/SSE URL against scheme, credential, and SSRF rules.
pub(super) fn validate_mcp_url(server_name: &str, raw: &str) -> Result<String, ProviderError> {
    if has_control_chars(raw) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not contain control characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not be empty"
        )));
    }
    if contains_placeholder(trimmed) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: `url` contains an unresolved IDE placeholder; add this server in Shale settings with its real URL"
        )));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ProviderError::InvalidConfig(format!("MCP server `{server_name}`: invalid URL"))
    })?;
    match parsed.scheme() {
        "https" | "http" => {}
        other => {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: unsupported URL scheme `{other}` (use https or loopback http)"
            )));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || authority_has_at(trimmed) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not embed credentials; use headers stored in the OS keychain"
        )));
    }
    if parsed.fragment().is_some() {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not contain a fragment"
        )));
    }
    if let Some(query) = parsed.query() {
        let lower_q = query.to_ascii_lowercase();
        for forbidden in ["key=", "api_key=", "apikey=", "token=", "secret=", "auth="] {
            if lower_q.contains(forbidden) {
                return Err(ProviderError::InvalidConfig(format!(
                    "MCP server `{server_name}`: URL query string must not carry credentials"
                )));
            }
        }
    }
    if is_blocked_host(&parsed) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL targets a blocked link-local, unspecified, or metadata address"
        )));
    }
    if parsed.scheme() == "http" && !is_loopback_url(&parsed) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: plain http:// is only allowed for loopback MCP servers; use https://"
        )));
    }
    Ok(trimmed.to_owned())
}
