//! Privacy-first, opt-in release update checker with pure-Rust FIPS 180-4 SHA-256
//! verification and SemVer 2.0.0 ordering.
//!
//! Update checks are strictly manual/opt-in and never run automatically in the
//! background. Every remote request enforces:
//! - `https://` transport for remote hosts (loopback `http://127.0.0.1` / `[::1]` /
//!   `localhost` is permitted only for local mock servers and tests),
//! - SSRF protection blocking private networks, link-local ranges, unspecified
//!   addresses, multicast, and cloud metadata endpoints,
//! - `reqwest::redirect::Policy::none()` on the HTTP client: primary release
//!   API endpoints never follow redirects, while release asset / `SHA256SUMS.txt`
//!   downloads manually follow at most [`MAX_ASSET_REDIRECTS`] redirects only to
//!   [`ALLOWED_ASSET_REDIRECT_HOSTS`] (or loopback when checking a local mock
//!   endpoint) after re-validating HTTPS and SSRF rules on every hop,
//! - a strict 10-second timeout, and
//! - a 2 MiB response body cap.
//!
//! Checksums are reported only from a `SHA256SUMS.txt` whose detached minisign
//! signature verifies against the release key compiled into this crate.

mod checksum;
mod download;
mod endpoint;
mod platform;
mod version;

use std::error::Error as StdError;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::Resolve;
use serde::{Deserialize, Serialize};
use shale_net::DnsPolicy;
use thiserror::Error;
use url::Url;

use crate::http::{HardenedClient, HttpSendError, ProxyMode, build_hardened_client};
use crate::release_signature::{ReleaseKey, SIGNATURE_SUFFIX};

pub use checksum::{
    Sha256, ct_eq, parse_sha256_sums, sha256, sha256_hex, verify_bytes_sha256, verify_file_sha256,
};
pub use download::{
    MAX_UPDATE_DOWNLOAD_BYTES, UPDATE_DOWNLOAD_CONNECT_TIMEOUT, UPDATE_DOWNLOAD_IDLE_TIMEOUT,
    UpdateDownloadOptions, UpdateDownloadPhase, VerifiedUpdateFile, download_verified_asset,
    download_verified_asset_with_options, update_endpoint_is_loopback,
};
pub use endpoint::{
    ALLOWED_ASSET_REDIRECT_HOSTS, MAX_ASSET_REDIRECTS, is_allowed_asset_redirect_host,
    validate_asset_redirect_url,
};
use endpoint::{is_redirect_status, resolve_redirect_location, validate_endpoint_url};
pub use platform::{
    LinuxPackageFormat, TARGET_LINUX_ARM64, TARGET_LINUX_X86_64, TARGET_MACOS_ARM64,
    TARGET_MACOS_X86_64, TARGET_UNKNOWN, TARGET_WINDOWS_ARM64, TARGET_WINDOWS_X86_64,
    current_platform_target, platform_target_for,
};
use platform::{find_checksums_asset, select_platform_asset, unverified_release};
pub use version::SemVer;

/// Default GitHub Releases API endpoint for Shale stable releases.
pub const DEFAULT_GITHUB_RELEASE_URL: &str =
    "https://api.github.com/repos/nkmohit/shale/releases/latest";

/// Strict HTTP timeout applied to every update-check request.
pub const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum response body size (2 MiB) accepted for release metadata or checksum manifests.
pub const MAX_UPDATE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum characters included in an HTTP error summary.
const MAX_HTTP_ERROR_SUMMARY_CHARS: usize = 300;

/// Errors returned by release version parsing, checksum verification, and update checks.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UpdateError {
    /// Endpoint or asset URL violated HTTPS, SSRF, or syntax rules.
    #[error("invalid update URL: {0}")]
    InvalidUrl(String),

    /// Version or release tag failed SemVer 2.0.0 parsing.
    #[error("invalid semantic version: {0}")]
    InvalidVersion(String),

    /// Expected SHA-256 hex digest was malformed (must be 64 hex characters).
    #[error("invalid SHA-256 checksum format: {0}")]
    InvalidChecksumFormat(String),

    /// Computed SHA-256 digest did not match the expected digest.
    #[error("SHA-256 checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    /// Upstream server returned a non-2xx HTTP status (including blocked redirects).
    #[error("update HTTP {status}: {message}")]
    Http { status: u16, message: String },

    /// Network, TLS, DNS, or timeout failure during the update request.
    #[error("update network error: {0}")]
    Network(String),

    /// Response exceeded [`MAX_UPDATE_RESPONSE_BYTES`].
    #[error("update response exceeded maximum allowed size of {limit_bytes} bytes")]
    ResponseTooLarge { limit_bytes: usize },

    /// Release API payload was invalid JSON or missing required fields.
    #[error("invalid release payload: {0}")]
    InvalidPayload(String),

    /// `SHA256SUMS.txt` was missing, unsigned, signed by another key, tampered
    /// with, or signed for a different release.
    #[error("release checksums could not be authenticated: {0}")]
    UntrustedManifest(String),

    /// A newer release exists, but its checksum manifest could not be
    /// authenticated. Carries no download URL or digest, so callers can tell the user
    /// about the version without offering an unverified download.
    #[error(
        "Shale v{version} is newer than this version but could not be verified, \
         so it is not offered for download ({reason})"
    )]
    UnverifiedRelease { version: SemVer, reason: String },

    /// Download was cancelled before verification completed.
    #[error("update download cancelled")]
    Cancelled,

    /// Local filesystem error while reading an artifact for verification.
    #[error("I/O error while verifying artifact: {0}")]
    Io(String),
}

// ---------------------------------------------------------------------------
// Release update checker & SSRF-hardened URL validation
// ---------------------------------------------------------------------------

/// Metadata describing an available newer Shale release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseUpdateInfo {
    /// Parsed semantic version of the latest release.
    pub version: SemVer,
    /// Raw release tag string (e.g. `"v0.2.0"`).
    pub tag: String,
    /// HTTPS link to the human-readable release page.
    pub release_url: String,
    /// Release notes body from the GitHub Release payload.
    pub release_notes: String,
    /// Selected release archive filename for the target platform, if present.
    pub asset_name: Option<String>,
    /// Verified HTTPS download URL for the selected platform archive, if present.
    pub asset_url: Option<String>,
    /// Expected lowercase 64-char SHA-256 digest from the signature-verified
    /// `SHA256SUMS.txt`. `None` only when no platform archive was selected.
    pub expected_sha256: Option<String>,
}

/// Result of a manual update check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateStatus {
    /// The installed version is equal to or newer than the latest release.
    UpToDate,
    /// A strictly newer release is available.
    UpdateAvailable(ReleaseUpdateInfo),
}

#[derive(Debug, Deserialize)]
struct GitHubReleasePayload {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
}

/// Opt-in GitHub Releases update checker with HTTPS/SSRF enforcement and
/// signed `SHA256SUMS.txt` manifest verification.
#[derive(Debug, Clone)]
pub struct UpdateChecker {
    endpoint: String,
    allow_loopback_assets: bool,
    include_prereleases: bool,
    target: String,
    package_format: Option<LinuxPackageFormat>,
    /// `None` when this build has no pinned release key; manifests are then
    /// rejected rather than trusted.
    release_key: Option<ReleaseKey>,
    client: HardenedClient,
}

impl UpdateChecker {
    /// Creates an [`UpdateChecker`] targeting [`DEFAULT_GITHUB_RELEASE_URL`]
    /// for the current host platform.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidUrl`] or [`UpdateError::Network`] if the
    /// HTTP client cannot be constructed.
    pub fn new() -> Result<Self, UpdateError> {
        Self::with_endpoint(DEFAULT_GITHUB_RELEASE_URL)
    }

    /// Creates an [`UpdateChecker`] targeting a custom release endpoint.
    ///
    /// Remote endpoints must use `https://` and must not resolve to private,
    /// link-local, or cloud metadata hosts. Loopback `http://127.0.0.1` is
    /// permitted for local mock servers.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidUrl`] if `endpoint` fails validation or
    /// [`UpdateError::Network`] if the HTTP client fails to initialize.
    pub fn with_endpoint(endpoint: impl Into<String>) -> Result<Self, UpdateError> {
        Self::build(endpoint.into(), None, None)
    }

    /// Creates an [`UpdateChecker`] targeting a custom release endpoint backed
    /// by a custom inner DNS resolver wrapped in [`crate::ValidatingDnsResolver`]
    /// (primarily for testing).
    ///
    /// Proxies are disabled so connect-time DNS validation always sees the
    /// target host, even when `HTTPS_PROXY` is set in the environment.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidUrl`] if `endpoint` fails validation or
    /// [`UpdateError::Network`] if the HTTP client fails to initialize.
    pub fn with_endpoint_and_resolver(
        endpoint: impl Into<String>,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Self, UpdateError> {
        Self::build(endpoint.into(), Some(resolver), None)
    }

    /// Like [`Self::with_endpoint_and_resolver`], but sends every request
    /// through `proxy` after validating the target hostname.
    ///
    /// `proxy` is not included in errors because it may embed credentials.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidUrl`] if `endpoint` or `proxy` is invalid,
    /// or [`UpdateError::Network`] if the HTTP client fails to initialize.
    pub fn with_endpoint_resolver_and_proxy(
        endpoint: impl Into<String>,
        resolver: Arc<dyn Resolve>,
        proxy: &str,
    ) -> Result<Self, UpdateError> {
        Self::build(endpoint.into(), Some(resolver), Some(proxy))
    }

    fn build(
        raw: String,
        resolver: Option<Arc<dyn Resolve>>,
        explicit_proxy: Option<&str>,
    ) -> Result<Self, UpdateError> {
        let validated = validate_endpoint_url(&raw, true)?;
        let dns_policy = if validated.is_loopback {
            DnsPolicy::LoopbackOnly
        } else {
            DnsPolicy::PublicOnly
        };
        let mode = if let Some(raw_proxy) = explicit_proxy {
            ProxyMode::explicit(raw_proxy)
                .map_err(|_| UpdateError::InvalidUrl("proxy URL is not valid".to_owned()))?
        } else if validated.is_loopback || resolver.is_some() {
            // Custom resolvers are the connect-time test path. Bypass ambient
            // proxies so the validating resolver is actually invoked.
            ProxyMode::direct()
        } else {
            ProxyMode::system()
        };
        let client = build_hardened_client(
            mode,
            Some(UPDATE_CHECK_TIMEOUT),
            UPDATE_CHECK_TIMEOUT,
            dns_policy,
            resolver,
        )
        .map_err(|err| {
            let message = match err {
                crate::error::ProviderError::InvalidConfig(message) => message,
                other => other.to_string(),
            };
            UpdateError::Network(message)
        })?;

        Ok(Self {
            endpoint: validated.url,
            allow_loopback_assets: validated.is_loopback,
            include_prereleases: false,
            target: current_platform_target().to_owned(),
            package_format: None,
            release_key: ReleaseKey::pinned()?,
            client,
        })
    }

    /// Overrides the target platform triple used to select a matching release asset
    /// (e.g. `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`).
    #[must_use]
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = target.into();
        self
    }

    /// Restricts the selected asset to the package format that installed this
    /// binary. `None` keeps the default choice: the AppImage or archive.
    #[must_use]
    pub fn with_package_format(mut self, format: Option<LinuxPackageFormat>) -> Self {
        self.package_format = format;
        self
    }

    /// Replaces the compiled-in release signing key with `public_key`, the
    /// base64 line of a `minisign.pub` file (primarily for testing).
    ///
    /// # Errors
    /// Returns [`UpdateError::UntrustedManifest`] if `public_key` is malformed.
    pub fn with_release_public_key(mut self, public_key: &str) -> Result<Self, UpdateError> {
        self.release_key = Some(ReleaseKey::from_base64(public_key)?);
        Ok(self)
    }

    /// Opts in to receiving pre-release updates (releases flagged with
    /// `"prerelease": true` or tags containing a SemVer pre-release suffix).
    ///
    /// By default, stable installations ignore pre-releases. Installations
    /// already running a pre-release version continue to receive newer
    /// pre-releases and the corresponding stable release.
    #[must_use]
    pub fn with_prereleases(mut self, include: bool) -> Self {
        self.include_prereleases = include;
        self
    }

    /// Queries the configured release endpoint and compares the latest tag
    /// against `current_version`.
    ///
    /// This method is strictly opt-in/manual: call it only when the user asks
    /// to check for updates or has explicitly opted into update checks.
    ///
    /// # Errors
    /// Returns an [`UpdateError`] on invalid versions, HTTP errors (including
    /// blocked redirects or redirect loops), oversized payloads, malformed
    /// JSON, missing checksum entries, or SSRF/HTTPS/allowlist violations in
    /// release asset URLs. A newer release whose `SHA256SUMS.txt` is missing,
    /// unsigned, or wrongly signed yields [`UpdateError::UnverifiedRelease`].
    pub async fn check_latest_release(
        &self,
        current_version: &str,
    ) -> Result<UpdateStatus, UpdateError> {
        let current = SemVer::parse_tag(current_version)?;
        let body = self.fetch_capped(&self.endpoint, true, 0).await?;

        let payload: GitHubReleasePayload = serde_json::from_slice(&body)
            .map_err(|e| UpdateError::InvalidPayload(format!("invalid release JSON: {e}")))?;

        if payload.draft {
            return Ok(UpdateStatus::UpToDate);
        }

        let latest = SemVer::parse_tag(&payload.tag_name)?;
        let is_prerelease = payload.prerelease || latest.pre.is_some();
        let allow_prerelease = self.include_prereleases || current.pre.is_some();
        if is_prerelease && !allow_prerelease {
            return Ok(UpdateStatus::UpToDate);
        }

        if latest <= current {
            return Ok(UpdateStatus::UpToDate);
        }

        let release_url = validate_endpoint_url(&payload.html_url, self.allow_loopback_assets)?.url;

        let selected_asset =
            select_platform_asset(&payload.assets, &self.target, self.package_format);
        let (asset_name, asset_url) = match selected_asset {
            Some(asset) => {
                let valid_url =
                    validate_endpoint_url(&asset.browser_download_url, self.allow_loopback_assets)?
                        .url;
                (Some(asset.name.clone()), Some(valid_url))
            }
            None => (None, None),
        };

        // Every genuine release has a signed manifest. Without one nothing shows
        // who published the release, whether or not a file matches this platform.
        let Some(sums_asset) = find_checksums_asset(&payload.assets) else {
            let cause = UpdateError::UntrustedManifest("release has no SHA256SUMS.txt".to_owned());
            return Err(unverified_release(&latest, &cause));
        };
        let sums_url =
            validate_endpoint_url(&sums_asset.browser_download_url, self.allow_loopback_assets)?
                .url;
        let sums_bytes = self
            .fetch_capped(&sums_url, false, MAX_ASSET_REDIRECTS)
            .await?;
        self.authenticate_manifest(&payload, sums_asset, &sums_bytes)
            .await
            .map_err(|cause| unverified_release(&latest, &cause))?;
        let sums_text = String::from_utf8(sums_bytes).map_err(|_| {
            UpdateError::InvalidPayload("SHA256SUMS manifest is not valid UTF-8".to_owned())
        })?;
        let sums = parse_sha256_sums(&sums_text);
        let expected_sha256 = match asset_name.as_deref() {
            Some(name) => {
                let digest = sums.get(name).cloned().ok_or_else(|| {
                    UpdateError::InvalidPayload(format!(
                        "SHA256SUMS manifest missing valid checksum entry for `{name}`"
                    ))
                })?;
                Some(digest)
            }
            None => None,
        };

        Ok(UpdateStatus::UpdateAvailable(ReleaseUpdateInfo {
            version: latest,
            tag: payload.tag_name,
            release_url,
            release_notes: payload.body.unwrap_or_default(),
            asset_name,
            asset_url,
            expected_sha256,
        }))
    }

    /// Verifies the detached signature published next to `sums_asset`.
    async fn authenticate_manifest(
        &self,
        payload: &GitHubReleasePayload,
        sums_asset: &GitHubReleaseAsset,
        sums_bytes: &[u8],
    ) -> Result<(), UpdateError> {
        let release_key = self.release_key.as_ref().ok_or_else(|| {
            UpdateError::UntrustedManifest(
                "this build has no pinned release signing key".to_owned(),
            )
        })?;
        let signature_name = format!("{}{SIGNATURE_SUFFIX}", sums_asset.name);
        let signature_asset = payload
            .assets
            .iter()
            .find(|asset| asset.name.eq_ignore_ascii_case(&signature_name))
            .ok_or_else(|| {
                UpdateError::UntrustedManifest(format!("release has no `{signature_name}`"))
            })?;
        let signature_url = validate_endpoint_url(
            &signature_asset.browser_download_url,
            self.allow_loopback_assets,
        )?
        .url;
        let signature = self
            .fetch_capped(&signature_url, false, MAX_ASSET_REDIRECTS)
            .await?;
        release_key.verify_manifest(sums_bytes, &signature, &payload.tag_name)
    }

    async fn fetch_capped(
        &self,
        url: &str,
        github_api: bool,
        max_redirects: usize,
    ) -> Result<Vec<u8>, UpdateError> {
        tokio::time::timeout(
            UPDATE_CHECK_TIMEOUT,
            self.fetch_capped_inner(url, github_api, max_redirects),
        )
        .await
        .map_err(|_| UpdateError::Network("update request timed out".to_owned()))?
    }

    async fn fetch_capped_inner(
        &self,
        url: &str,
        github_api: bool,
        max_redirects: usize,
    ) -> Result<Vec<u8>, UpdateError> {
        let mut current = url.to_owned();
        let mut visited = Vec::with_capacity(max_redirects.saturating_add(1));

        for hop in 0..=max_redirects {
            visited.push(current.clone());

            Url::parse(&current)
                .map_err(|err| UpdateError::InvalidUrl(format!("invalid request URL: {err}")))?;
            let mut req = self.client.get(&current);
            if github_api {
                req = req
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28");
            }
            // `send` preflights this hop, including each followed redirect.
            let mut resp = req.send().await.map_err(|err| match err {
                HttpSendError::Preflight(preflight) => UpdateError::Network(preflight.to_string()),
                HttpSendError::Transport(transport) => {
                    UpdateError::Network(format_reqwest_error(transport))
                }
            })?;

            let status = resp.status();
            if is_redirect_status(status) && max_redirects > 0 {
                if hop >= max_redirects {
                    return Err(UpdateError::Http {
                        status: status.as_u16(),
                        message: format!("too many redirects (maximum {max_redirects} allowed)"),
                    });
                }

                let location = resolve_redirect_location(&current, &resp)?;
                let validated_next =
                    validate_asset_redirect_url(&location, self.allow_loopback_assets)?;
                if visited.iter().any(|seen| seen == &validated_next) {
                    return Err(UpdateError::Http {
                        status: status.as_u16(),
                        message: "redirect loop detected".to_owned(),
                    });
                }
                current = validated_next;
                continue;
            }

            if !status.is_success() {
                let summary = read_error_summary(resp).await;
                return Err(UpdateError::Http {
                    status: status.as_u16(),
                    message: summary,
                });
            }

            if let Some(content_len) = resp.content_length()
                && content_len > MAX_UPDATE_RESPONSE_BYTES as u64
            {
                return Err(UpdateError::ResponseTooLarge {
                    limit_bytes: MAX_UPDATE_RESPONSE_BYTES,
                });
            }

            let mut buf = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| UpdateError::Network(format_reqwest_error(e)))?
            {
                if buf.len().saturating_add(chunk.len()) > MAX_UPDATE_RESPONSE_BYTES {
                    return Err(UpdateError::ResponseTooLarge {
                        limit_bytes: MAX_UPDATE_RESPONSE_BYTES,
                    });
                }
                buf.extend_from_slice(&chunk);
            }
            return Ok(buf);
        }

        Err(UpdateError::Http {
            status: reqwest::StatusCode::FOUND.as_u16(),
            message: format!("too many redirects (maximum {max_redirects} allowed)"),
        })
    }
}

fn format_reqwest_error(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut chain = err.to_string();
    let mut source = StdError::source(&err);
    let mut depth = 0;
    while let Some(src) = source {
        let s = src.to_string();
        if !chain.contains(&s) {
            chain.push_str(": ");
            chain.push_str(&s);
        }
        source = src.source();
        depth += 1;
        if depth > 6 {
            break;
        }
    }
    crate::error::redact(&chain, None)
}

async fn read_error_summary(mut resp: reqwest::Response) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = 4096usize.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= 4096 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        resp.status()
            .canonical_reason()
            .unwrap_or("request failed")
            .to_owned()
    } else {
        let scrubbed = crate::error::redact(&compact, None);
        scrubbed
            .chars()
            .take(MAX_HTTP_ERROR_SUMMARY_CHARS)
            .collect()
    }
}
