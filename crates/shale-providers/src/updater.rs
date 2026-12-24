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

use std::cmp::Ordering;
use std::collections::HashMap;
use std::error::Error as StdError;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::Resolve;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::http::{
    DnsPolicy, HardenedClient, HttpSendError, ProxyMode, build_hardened_client, is_blocked_ip,
    is_loopback_ip, is_private_ip,
};
use crate::release_signature::{ReleaseKey, SIGNATURE_SUFFIX};

/// Default GitHub Releases API endpoint for Shale stable releases.
pub const DEFAULT_GITHUB_RELEASE_URL: &str =
    "https://api.github.com/repos/nkmohit/shale/releases/latest";

/// Strict HTTP timeout applied to every update-check request.
pub const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum response body size (2 MiB) accepted for release metadata or checksum manifests.
pub const MAX_UPDATE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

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

/// Platform target triple for Apple Silicon macOS release assets.
pub const TARGET_MACOS_ARM64: &str = "aarch64-apple-darwin";
/// Platform target triple for Intel macOS release assets.
pub const TARGET_MACOS_X86_64: &str = "x86_64-apple-darwin";
/// Platform target triple for Linux x86_64 release assets.
pub const TARGET_LINUX_X86_64: &str = "x86_64-unknown-linux-gnu";
/// Platform target triple for Linux ARM64 release assets.
pub const TARGET_LINUX_ARM64: &str = "aarch64-unknown-linux-gnu";
/// Platform target triple for Windows x86_64 release assets.
pub const TARGET_WINDOWS_X86_64: &str = "x86_64-pc-windows-msvc";
/// Platform target triple for Windows ARM64 release assets.
pub const TARGET_WINDOWS_ARM64: &str = "aarch64-pc-windows-msvc";
/// Fallback target label returned when the host OS/architecture has no known release triple.
pub const TARGET_UNKNOWN: &str = "unknown";

/// Streaming buffer size used when hashing files on disk (64 KiB).
const FILE_HASH_CHUNK_BYTES: usize = 64 * 1024;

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

    /// Local filesystem error while reading an artifact for verification.
    #[error("I/O error while verifying artifact: {0}")]
    Io(String),
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 + constant-time comparison
// ---------------------------------------------------------------------------

/// FIPS 180-4 initial hash values `H^(0)`.
const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// FIPS 180-4 SHA-256 round constants `K[0..64]`.
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher.
#[derive(Debug, Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Creates a new SHA-256 hasher initialized to the FIPS 180-4 IV.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    /// Feeds arbitrary bytes into the running hash state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buffer_len > 0 {
            let needed = 64 - self.buffer_len;
            let take = data.len().min(needed);
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];

            if self.buffer_len == 64 {
                let block = self.buffer;
                compress_block(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            compress_block(&mut self.state, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    /// Finalizes padding and returns the 32-byte SHA-256 digest.
    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);

        // Append single 1-bit (`0x80`) followed by zero padding.
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            for b in &mut self.buffer[self.buffer_len..64] {
                *b = 0;
            }
            let block = self.buffer;
            compress_block(&mut self.state, &block);
            self.buffer = [0u8; 64];
            self.buffer_len = 0;
        }

        for b in &mut self.buffer[self.buffer_len..56] {
            *b = 0;
        }

        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let final_block = self.buffer;
        compress_block(&mut self.state, &final_block);

        let mut digest = [0u8; 32];
        for (idx, word) in self.state.iter().enumerate() {
            let bytes = word.to_be_bytes();
            let offset = idx * 4;
            digest[offset..offset + 4].copy_from_slice(&bytes);
        }
        digest
    }
}

fn compress_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, word) in w.iter_mut().take(16).enumerate() {
        let off = i * 4;
        *word = u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the 32-byte FIPS 180-4 SHA-256 digest of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

/// Computes the lowercase 64-character hexadecimal SHA-256 digest of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    encode_hex(&sha256(data))
}

/// Constant-time byte-slice comparison for cryptographic digests.
///
/// Returns `false` if slices differ in length; otherwise compares every byte
/// without early exit.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[(b >> 4) as usize]));
        out.push(char::from(HEX[(b & 0x0f) as usize]));
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_sha256_hex(expected_hex: &str) -> Result<([u8; 32], String), UpdateError> {
    let trimmed = expected_hex.trim();
    if trimmed.len() != 64 || !trimmed.is_ascii() {
        return Err(UpdateError::InvalidChecksumFormat(format!(
            "expected 64 hex characters, got {} bytes",
            trimmed.len()
        )));
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[idx * 2]).ok_or_else(|| {
            UpdateError::InvalidChecksumFormat("checksum contains non-hex characters".to_owned())
        })?;
        let lo = hex_nibble(bytes[idx * 2 + 1]).ok_or_else(|| {
            UpdateError::InvalidChecksumFormat("checksum contains non-hex characters".to_owned())
        })?;
        *slot = (hi << 4) | lo;
    }
    Ok((out, trimmed.to_ascii_lowercase()))
}

// ---------------------------------------------------------------------------
// SHA256SUMS parsing and verification helpers
// ---------------------------------------------------------------------------

/// Parses a `SHA256SUMS.txt` manifest mapping filenames to lowercase 64-char hex digests.
///
/// Supports GNU coreutils text (`<64-hex>  <filename>`) and binary
/// (`<64-hex> *<filename>`) formats, as well as Windows CRLF line endings,
/// leading UTF-8 BOM (`\u{feff}`), and leading/trailing whitespace. Blank
/// lines, `#` comments, and malformed entries (bad hex length, non-hex digits,
/// missing separator, path traversal, or control characters) are rejected
/// cleanly without erroring the whole file.
#[must_use]
pub fn parse_sha256_sums(contents: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    for raw_line in contents.lines() {
        let trimmed = raw_line
            .trim_end_matches('\r')
            .trim()
            .trim_start_matches('\u{feff}')
            .trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.len() < 66 || !trimmed.is_char_boundary(64) {
            continue;
        }
        let (digest, rest) = trimmed.split_at(64);
        if !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let filename_raw = if let Some(f) = rest.strip_prefix("  ") {
            f
        } else if let Some(f) = rest.strip_prefix(" *") {
            f
        } else if rest.starts_with([' ', '\t']) {
            let after_ws = rest.trim_start_matches([' ', '\t']);
            after_ws.strip_prefix('*').unwrap_or(after_ws)
        } else {
            continue;
        };

        let cleaned = filename_raw.trim();
        let normalized = cleaned.strip_prefix("./").unwrap_or(cleaned);
        if !is_safe_artifact_filename(normalized) {
            continue;
        }
        map.insert(normalized.to_owned(), digest.to_ascii_lowercase());
    }
    map
}

fn is_safe_artifact_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Verifies `bytes` against `expected_hex` using constant-time SHA-256 comparison.
///
/// # Errors
/// Returns [`UpdateError::InvalidChecksumFormat`] if `expected_hex` is not a
/// valid 64-character hex digest, or [`UpdateError::ChecksumMismatch`] if the
/// computed digest does not match.
pub fn verify_bytes_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), UpdateError> {
    let (expected_bytes, expected_lower) = decode_sha256_hex(expected_hex)?;
    let actual_bytes = sha256(bytes);
    if ct_eq(&actual_bytes, &expected_bytes) {
        Ok(())
    } else {
        Err(UpdateError::ChecksumMismatch {
            expected: expected_lower,
            actual: encode_hex(&actual_bytes),
        })
    }
}

/// Streams a file from disk and verifies its SHA-256 digest in constant time.
///
/// # Errors
/// Returns [`UpdateError::InvalidChecksumFormat`] if `expected_hex` is malformed,
/// [`UpdateError::Io`] if the file cannot be read, or
/// [`UpdateError::ChecksumMismatch`] if the digest does not match.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), UpdateError> {
    let (expected_bytes, expected_lower) = decode_sha256_hex(expected_hex)?;
    let mut file = File::open(path).map_err(|e| UpdateError::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; FILE_HASH_CHUNK_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| UpdateError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_bytes = hasher.finalize();
    if ct_eq(&actual_bytes, &expected_bytes) {
        Ok(())
    } else {
        Err(UpdateError::ChecksumMismatch {
            expected: expected_lower,
            actual: encode_hex(&actual_bytes),
        })
    }
}

// ---------------------------------------------------------------------------
// SemVer 2.0.0 parser and ordering
// ---------------------------------------------------------------------------

/// Semantic version (`MAJOR.MINOR.PATCH[-PRERELEASE]`) with SemVer 2.0.0 ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    /// Parses a version string or Git release tag (optional leading `v`/`V`,
    /// optional `-prerelease`, optional ignored `+build` metadata).
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidVersion`] for malformed version strings.
    pub fn parse_tag(raw: &str) -> Result<Self, UpdateError> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);

        if without_v.is_empty() {
            return Err(UpdateError::InvalidVersion(
                "empty version string".to_owned(),
            ));
        }

        // Strip optional `+build` metadata (validated, ignored for precedence).
        let main_and_pre = match without_v.split_once('+') {
            Some((head, build)) => {
                if !is_valid_build_metadata(build) {
                    return Err(UpdateError::InvalidVersion(format!(
                        "invalid build metadata in `{trimmed}`"
                    )));
                }
                head
            }
            None => without_v,
        };

        let (core, pre) = match main_and_pre.split_once('-') {
            Some((core, pre_str)) => {
                if !is_valid_prerelease(pre_str) {
                    return Err(UpdateError::InvalidVersion(format!(
                        "invalid pre-release identifier in `{trimmed}`"
                    )));
                }
                (core, Some(pre_str.to_owned()))
            }
            None => (main_and_pre, None),
        };

        let mut parts = core.split('.');
        let major_str = parts
            .next()
            .ok_or_else(|| UpdateError::InvalidVersion(format!("missing major in `{trimmed}`")))?;
        let minor_str = parts
            .next()
            .ok_or_else(|| UpdateError::InvalidVersion(format!("missing minor in `{trimmed}`")))?;
        let patch_str = parts
            .next()
            .ok_or_else(|| UpdateError::InvalidVersion(format!("missing patch in `{trimmed}`")))?;
        if parts.next().is_some() {
            return Err(UpdateError::InvalidVersion(format!(
                "too many numeric components in `{trimmed}`"
            )));
        }

        let major = parse_semver_num(major_str, trimmed)?;
        let minor = parse_semver_num(minor_str, trimmed)?;
        let patch = parse_semver_num(patch_str, trimmed)?;

        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

fn parse_semver_num(part: &str, full: &str) -> Result<u64, UpdateError> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UpdateError::InvalidVersion(format!(
            "non-numeric version component `{part}` in `{full}`"
        )));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(UpdateError::InvalidVersion(format!(
            "leading zero in version component `{part}` in `{full}`"
        )));
    }
    part.parse::<u64>()
        .map_err(|_| UpdateError::InvalidVersion(format!("version component overflow in `{full}`")))
}

fn is_valid_prerelease(pre: &str) -> bool {
    if pre.is_empty() {
        return false;
    }
    pre.split('.').all(|ident| {
        if ident.is_empty() {
            return false;
        }
        let valid_chars = ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !valid_chars {
            return false;
        }
        // Numeric pre-release identifiers must not include leading zeros.
        let all_digits = ident.bytes().all(|b| b.is_ascii_digit());
        !(all_digits && ident.len() > 1 && ident.starts_with('0'))
    })
}

fn is_valid_build_metadata(build: &str) -> bool {
    !build.is_empty()
        && build.split('.').all(|ident| {
            !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pre {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| compare_prerelease(self.pre.as_deref(), other.pre.as_deref()))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        // Stable release always sorts higher than pre-release of the same version.
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(lhs), Some(rhs)) => {
            let mut l_iter = lhs.split('.');
            let mut r_iter = rhs.split('.');
            loop {
                match (l_iter.next(), r_iter.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(li), Some(ri)) => {
                        let ord = compare_pre_ident(li, ri);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

fn compare_pre_ident(a: &str, b: &str) -> Ordering {
    let a_num = !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit());
    let b_num = !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit());
    match (a_num, b_num) {
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        // SemVer 2.0.0 §11.4.3: numeric identifiers always have lower precedence.
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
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

/// Linux package that installed the running binary.
///
/// Such an installation must be updated with the same kind of package, so the
/// checker offers it that file instead of the default AppImage or tarball.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxPackageFormat {
    /// Debian package (`.deb`).
    Deb,
    /// RPM package (`.rpm`).
    Rpm,
    /// Flatpak bundle (`.flatpak`).
    Flatpak,
}

impl LinuxPackageFormat {
    const ALL: [Self; 3] = [Self::Deb, Self::Rpm, Self::Flatpak];

    /// Parses the `share/shale/package-format` marker that
    /// `packaging/linux/build-packages.sh` writes into every package.
    #[must_use]
    pub fn from_marker(marker: &str) -> Option<Self> {
        let marker = marker.trim();
        Self::ALL
            .into_iter()
            .find(|format| &format.file_suffix()[1..] == marker)
    }

    const fn file_suffix(self) -> &'static str {
        match self {
            Self::Deb => ".deb",
            Self::Rpm => ".rpm",
            Self::Flatpak => ".flatpak",
        }
    }
}

/// Maps a Rust `target_os` and `target_arch` pair (as exposed by
/// [`std::env::consts::OS`] and [`std::env::consts::ARCH`]) to the canonical
/// Shale release target triple, or [`TARGET_UNKNOWN`] if unsupported.
#[must_use]
pub fn platform_target_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("macos", "aarch64") => TARGET_MACOS_ARM64,
        ("macos", "x86_64") => TARGET_MACOS_X86_64,
        ("linux", "x86_64") => TARGET_LINUX_X86_64,
        ("linux", "aarch64") => TARGET_LINUX_ARM64,
        ("windows", "x86_64") => TARGET_WINDOWS_X86_64,
        ("windows", "aarch64") => TARGET_WINDOWS_ARM64,
        _ => TARGET_UNKNOWN,
    }
}

/// Returns the canonical Shale release target triple for the host platform,
/// or [`TARGET_UNKNOWN`] when the host OS/architecture has no known release target.
#[must_use]
pub const fn current_platform_target() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        TARGET_MACOS_ARM64
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        TARGET_MACOS_X86_64
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        TARGET_LINUX_X86_64
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        TARGET_LINUX_ARM64
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        TARGET_WINDOWS_X86_64
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        TARGET_WINDOWS_ARM64
    } else {
        TARGET_UNKNOWN
    }
}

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
struct ValidatedEndpoint {
    url: String,
    is_loopback: bool,
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn authority_has_at(raw: &str) -> bool {
    let rest = if let Some((_, after_scheme)) = raw.split_once("://") {
        after_scheme
    } else if let Some(after_slashes) = raw.strip_prefix("//") {
        after_slashes
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.contains('@')
}

fn is_blocked_or_private_ip(ip: IpAddr) -> bool {
    is_blocked_ip(ip) || is_private_ip(ip)
}

fn validate_endpoint_url(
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
            if matches!(
                norm.as_str(),
                "metadata.google.internal"
                    | "metadata.goog"
                    | "metadata.aws.internal"
                    | "instance-data"
                    | "169.254.169.254"
            ) {
                return Err(UpdateError::InvalidUrl(
                    "URL points to a blocked cloud metadata host".to_owned(),
                ));
            }
            if norm == "localhost" || norm.ends_with(".localhost") {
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

fn is_redirect_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
            | reqwest::StatusCode::FOUND
            | reqwest::StatusCode::SEE_OTHER
            | reqwest::StatusCode::TEMPORARY_REDIRECT
            | reqwest::StatusCode::PERMANENT_REDIRECT
    )
}

fn resolve_redirect_location(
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
    /// by a custom inner DNS resolver wrapped in [`crate::http::ValidatingDnsResolver`]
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

fn is_sidecar_asset(name_lower: &str) -> bool {
    name_lower.contains("sha256sums")
        || name_lower.ends_with(".sha256")
        || name_lower.ends_with(".sha256.txt")
        || name_lower.ends_with(".sig")
        || name_lower.ends_with(".minisig")
        || name_lower.ends_with(".asc")
        || name_lower.ends_with(".zsync")
}

/// Packages are only offered to installations that came from the same format.
fn is_linux_package(name_lower: &str) -> bool {
    LinuxPackageFormat::ALL
        .iter()
        .any(|format| name_lower.ends_with(format.file_suffix()))
}

fn linux_appimage_arch(target_lower: &str) -> Option<&'static str> {
    if target_lower == TARGET_LINUX_X86_64 {
        Some("x86_64")
    } else if target_lower == TARGET_LINUX_ARM64 {
        Some("aarch64")
    } else {
        None
    }
}

fn matches_linux_appimage(name_lower: &str, target_lower: &str, arch: &str) -> bool {
    if !name_lower.ends_with(".appimage") {
        return false;
    }
    name_lower.contains(target_lower)
        || name_lower.contains(&format!("-{arch}.appimage"))
        || name_lower.contains(&format!("_{arch}.appimage"))
}

fn select_platform_asset<'a>(
    assets: &'a [GitHubReleaseAsset],
    target: &str,
    package_format: Option<LinuxPackageFormat>,
) -> Option<&'a GitHubReleaseAsset> {
    let target_lower = target.trim().to_ascii_lowercase();
    if target_lower.is_empty() || target_lower == TARGET_UNKNOWN {
        return None;
    }
    if let Some(format) = package_format {
        // No fallback to another format: an AppImage or tarball next to an
        // installed package would leave two copies of Shale on the system.
        return assets.iter().find(|asset| {
            let name_lower = asset.name.to_ascii_lowercase();
            name_lower.contains(&target_lower) && name_lower.ends_with(format.file_suffix())
        });
    }
    if let Some(arch) = linux_appimage_arch(&target_lower)
        && let Some(appimage) = assets.iter().find(|asset| {
            let name_lower = asset.name.to_ascii_lowercase();
            !is_sidecar_asset(&name_lower)
                && matches_linux_appimage(&name_lower, &target_lower, arch)
        })
    {
        return Some(appimage);
    }
    assets.iter().find(|asset| {
        let name_lower = asset.name.to_ascii_lowercase();
        !is_sidecar_asset(&name_lower)
            && !is_linux_package(&name_lower)
            && name_lower.contains(&target_lower)
    })
}

/// Names the newer release in the error, so that a failed signature check does
/// not hide from the user that an update exists.
fn unverified_release(version: &SemVer, cause: &UpdateError) -> UpdateError {
    UpdateError::UnverifiedRelease {
        version: version.clone(),
        reason: cause.to_string(),
    }
}

fn find_checksums_asset(assets: &[GitHubReleaseAsset]) -> Option<&GitHubReleaseAsset> {
    assets.iter().find(|asset| {
        let lower = asset.name.to_ascii_lowercase();
        lower == "sha256sums.txt" || lower == "sha256sums"
    })
}
