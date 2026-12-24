//! Checks the release address and every redirect.

use std::net::IpAddr;

use shale_net::{
    authority_has_at, has_control_chars, is_blocked_ip, is_loopback_host_name, is_loopback_ip,
    is_metadata_host_name, is_private_ip,
};
use url::Url;

use super::UpdateError;

/// Maximum number of validated HTTP redirects followed when fetching release
/// asset metadata such as `SHA256SUMS.txt`.
pub const MAX_ASSET_REDIRECTS: usize = 3;

/// Allowlisted GitHub release asset CDN hostnames permitted as redirect
/// targets when fetching release checksum manifests or assets.
pub const ALLOWED_ASSET_REDIRECT_HOSTS: &[&str] = &[
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
    "github.com",
];

/// Returns `true` if `host` (case-insensitive, ignoring any trailing DNS dot)
/// is an allowlisted GitHub release asset CDN host.
#[must_use]
pub fn is_allowed_asset_redirect_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    ALLOWED_ASSET_REDIRECT_HOSTS
        .iter()
        .any(|allowed| *allowed == normalized)
}

#[derive(Debug, Clone)]
pub(super) struct ValidatedEndpoint {
    pub(super) url: String,
    pub(super) is_loopback: bool,
}

fn is_blocked_or_private_ip(ip: IpAddr) -> bool {
    is_blocked_ip(ip) || is_private_ip(ip)
}

pub(super) fn validate_endpoint_url(
    raw: &str,
    allow_loopback: bool,
) -> Result<ValidatedEndpoint, UpdateError> {
    if has_control_chars(raw) {
        return Err(UpdateError::InvalidUrl(
            "URL must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::InvalidUrl("URL must not be empty".to_owned()));
    }
    let url =
        Url::parse(trimmed).map_err(|e| UpdateError::InvalidUrl(format!("malformed URL ({e})")))?;

    if !url.username().is_empty() || url.password().is_some() || authority_has_at(trimmed) {
        return Err(UpdateError::InvalidUrl(
            "URL must not embed credentials".to_owned(),
        ));
    }

    let is_loopback = match url.host() {
        Some(url::Host::Ipv4(v4)) => {
            let ip = IpAddr::V4(v4);
            if is_loopback_ip(ip) {
                true
            } else if is_blocked_or_private_ip(ip) {
                return Err(UpdateError::InvalidUrl(
                    "URL points to a blocked private, link-local, or unspecified IP".to_owned(),
                ));
            } else {
                false
            }
        }
        Some(url::Host::Ipv6(v6)) => {
            let ip = IpAddr::V6(v6);
            if is_loopback_ip(ip) {
                true
            } else if is_blocked_or_private_ip(ip) {
                return Err(UpdateError::InvalidUrl(
                    "URL points to a blocked private, link-local, or unspecified IP".to_owned(),
                ));
            } else {
                false
            }
        }
        Some(url::Host::Domain(domain)) => {
            let norm = domain.trim_end_matches('.').to_ascii_lowercase();
            if is_metadata_host_name(domain) {
                return Err(UpdateError::InvalidUrl(
                    "URL points to a blocked cloud metadata host".to_owned(),
                ));
            }
            if is_loopback_host_name(domain) {
                true
            } else if norm.ends_with(".local") || norm.ends_with(".lan") || !norm.contains('.') {
                return Err(UpdateError::InvalidUrl(
                    "URL points to a blocked local/private domain".to_owned(),
                ));
            } else {
                false
            }
        }
        None => {
            return Err(UpdateError::InvalidUrl("URL has no host".to_owned()));
        }
    };

    if is_loopback && !allow_loopback {
        return Err(UpdateError::InvalidUrl(
            "remote release payload must not reference loopback hosts".to_owned(),
        ));
    }

    match url.scheme() {
        "https" => {}
        "http" if is_loopback && allow_loopback => {}
        "http" => {
            return Err(UpdateError::InvalidUrl(
                "plain http:// is forbidden for remote update endpoints; use https://".to_owned(),
            ));
        }
        other => {
            return Err(UpdateError::InvalidUrl(format!(
                "unsupported URL scheme `{other}` (use https)"
            )));
        }
    }

    Ok(ValidatedEndpoint {
        url: url.to_string(),
        is_loopback,
    })
}

/// Validates a redirect target URL for release asset / `SHA256SUMS.txt` downloads.
///
/// Enforces full HTTPS and SSRF checks on every hop and restricts remote
/// redirect targets to [`ALLOWED_ASSET_REDIRECT_HOSTS`]. Loopback targets are
/// permitted only when `allow_loopback` is `true` (local mock servers).
///
/// # Errors
/// Returns [`UpdateError::InvalidUrl`] if `raw` violates HTTPS, SSRF,
/// credential, syntax, port, or GitHub release CDN host-allowlist rules.
pub fn validate_asset_redirect_url(raw: &str, allow_loopback: bool) -> Result<String, UpdateError> {
    let validated = validate_endpoint_url(raw, allow_loopback)?;
    if validated.is_loopback && allow_loopback {
        return Ok(validated.url);
    }

    let parsed = Url::parse(&validated.url)
        .map_err(|e| UpdateError::InvalidUrl(format!("malformed redirect URL ({e})")))?;
    if parsed.scheme() != "https" {
        return Err(UpdateError::InvalidUrl(
            "asset redirect target must use https://".to_owned(),
        ));
    }
    if parsed.port().is_some() {
        return Err(UpdateError::InvalidUrl(
            "asset redirect target must use the default HTTPS port".to_owned(),
        ));
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) if is_allowed_asset_redirect_host(domain) => {
            Ok(validated.url)
        }
        Some(url::Host::Domain(domain)) => Err(UpdateError::InvalidUrl(format!(
            "asset redirect host `{domain}` is not an allowlisted GitHub release host"
        ))),
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => Err(UpdateError::InvalidUrl(
            "asset redirect target must not be a raw IP address".to_owned(),
        )),
        None => Err(UpdateError::InvalidUrl(
            "asset redirect URL has no host".to_owned(),
        )),
    }
}

pub(super) fn is_redirect_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
            | reqwest::StatusCode::FOUND
            | reqwest::StatusCode::SEE_OTHER
            | reqwest::StatusCode::TEMPORARY_REDIRECT
            | reqwest::StatusCode::PERMANENT_REDIRECT
    )
}

pub(super) fn resolve_redirect_location(
    current_url: &str,
    resp: &reqwest::Response,
) -> Result<String, UpdateError> {
    let header_val = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .ok_or_else(|| {
            UpdateError::InvalidUrl("redirect response missing Location header".to_owned())
        })?;
    let raw_loc = header_val.to_str().map_err(|_| {
        UpdateError::InvalidUrl("redirect Location header is not valid ASCII".to_owned())
    })?;
    if has_control_chars(raw_loc) {
        return Err(UpdateError::InvalidUrl(
            "redirect Location must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw_loc.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::InvalidUrl(
            "redirect Location header must not be empty".to_owned(),
        ));
    }
    if authority_has_at(trimmed) {
        return Err(UpdateError::InvalidUrl(
            "redirect URL must not embed credentials".to_owned(),
        ));
    }
    let base = Url::parse(current_url)
        .map_err(|e| UpdateError::InvalidUrl(format!("invalid base URL for redirect ({e})")))?;
    let resolved = base
        .join(trimmed)
        .map_err(|e| UpdateError::InvalidUrl(format!("invalid redirect Location ({e})")))?;
    Ok(resolved.to_string())
}
