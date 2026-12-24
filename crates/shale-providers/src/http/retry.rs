//! Which failures are tried again, and how long to wait before that.

use std::error::Error as StdError;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{ProviderError, is_transient_status};

use super::http_date::parse_http_date;
use super::{
    INITIAL_RETRY_BACKOFF_MS, MAX_AUTO_RETRY_WAIT_SECS, MAX_RETRY_AFTER_SECS, MAX_TRANSIENT_RETRIES,
};

fn clamp_secs_f64(secs: f64) -> Option<Duration> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    if secs == 0.0 {
        return Some(Duration::ZERO);
    }
    let max_secs = MAX_RETRY_AFTER_SECS as f64;
    if secs >= max_secs {
        return Some(Duration::from_secs(MAX_RETRY_AFTER_SECS));
    }
    Some(Duration::from_secs_f64(secs))
}

fn parse_retry_after_ms(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let max_ms = MAX_RETRY_AFTER_SECS.saturating_mul(1000);
        let ms = trimmed.parse::<u64>().unwrap_or(max_ms).min(max_ms);
        return Some(Duration::from_millis(ms));
    }
    let ms = trimmed.parse::<f64>().ok()?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    clamp_secs_f64(ms / 1000.0)
}

fn parse_retry_after_header(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed
            .parse::<u64>()
            .unwrap_or(MAX_RETRY_AFTER_SECS)
            .min(MAX_RETRY_AFTER_SECS);
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        return clamp_secs_f64(secs);
    }
    let target = parse_http_date(trimmed)?;
    let wait = target.duration_since(now).unwrap_or(Duration::ZERO);
    Some(wait.min(Duration::from_secs(MAX_RETRY_AFTER_SECS)))
}

pub(super) fn duration_to_ceil_secs(d: Duration) -> u64 {
    d.as_secs()
        .saturating_add(u64::from(d.subsec_nanos() > 0))
        .min(MAX_RETRY_AFTER_SECS)
}

pub(super) fn retry_after_duration_at(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(ms_dur) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_ms)
    {
        return Some(ms_dur);
    }
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_retry_after_header(s, now))
}

pub(super) fn retry_after_duration(headers: &HeaderMap) -> Option<Duration> {
    retry_after_duration_at(headers, SystemTime::now())
}

pub(super) fn retry_after_secs_at(headers: &HeaderMap, now: SystemTime) -> Option<u64> {
    retry_after_duration_at(headers, now).map(duration_to_ceil_secs)
}

/// Parses `retry-after-ms` or `Retry-After` (numeric seconds or RFC 9110
/// HTTP-date) into whole seconds (rounded up), clamped to [`MAX_RETRY_AFTER_SECS`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    retry_after_secs_at(headers, SystemTime::now())
}

/// Reads Google's `RetryInfo` wait from an error object:
/// `details[].retryDelay`, a protobuf Duration such as `"37s"` or `"0.5s"`.
/// Gemini sends the wait only here, never in a `Retry-After` header.
fn retry_info_delay(error: &Value) -> Option<Duration> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .find_map(|detail| detail.get("retryDelay")?.as_str())
        .and_then(|raw| raw.trim().strip_suffix('s')?.parse::<f64>().ok())
        .and_then(clamp_secs_f64)
}

/// [`retry_info_delay`] in whole seconds, rounded up.
pub(crate) fn retry_info_secs(error: &Value) -> Option<u64> {
    retry_info_delay(error).map(duration_to_ceil_secs)
}

/// Finds a `RetryInfo` wait in an HTTP error body, which Gemini may wrap in an array.
pub(super) fn body_retry_delay(body: &str) -> Option<Duration> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    let value = value.get(0).unwrap_or(&value);
    retry_info_delay(value.get("error")?)
}

/// Whether a send failure is worth repeating: the connection timed out, was
/// reset, or closed before any response arrived.
///
/// Failures that would only repeat, such as a refused connection, a bad
/// certificate, a DNS error or an address blocked by policy, are reported at
/// once. So is a total request timeout, which already used its whole budget.
///
/// `retry_connect_timeout` is false for metadata requests, see [`send_request`].
pub(super) fn is_retryable_transport_error(
    err: &reqwest::Error,
    retry_connect_timeout: bool,
) -> bool {
    if err.is_timeout() {
        return retry_connect_timeout && err.is_connect();
    }
    let mut source = StdError::source(err);
    while let Some(cause) = source {
        if let Some(io_err) = cause.downcast_ref::<io::Error>()
            && matches!(
                io_err.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            )
        {
            return true;
        }
        // hyper reports a clean close before the response head without an
        // `io::Error`, and its error type is not re-exported by reqwest.
        if cause
            .to_string()
            .starts_with("connection closed before message completed")
        {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Whether a server error says that the model cannot read images at all.
pub(super) fn says_images_unsupported(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let contains = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    contains(&["image", "vision", "multimodal"])
        && contains(&["not supported", "unsupported", "not support"])
}

/// Returns a uniform pseudo-random value in `[0.0, 1.0)` for retry jitter.
fn jitter_unit() -> f64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut z = nanos.wrapping_add(n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

/// Computes bounded exponential backoff with ±25% jitter for `attempt` (0-indexed).
pub(super) fn retry_backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.min(10);
    let base_ms = INITIAL_RETRY_BACKOFF_MS.saturating_mul(1u64 << shift);
    let max_ms = MAX_AUTO_RETRY_WAIT_SECS.saturating_mul(1000);
    let capped_ms = base_ms.min(max_ms);
    let factor = 0.75 + 0.5 * jitter_unit();
    let jittered_ms = ((capped_ms as f64) * factor).round() as u64;
    Duration::from_millis(jittered_ms.clamp(1, max_ms))
}

/// Takes one retry from the request's budget and returns how long to wait first.
///
/// The provider's own delay is used as given, except that zero counts as no
/// stated delay, so that the retries are not all used up within an instant.
/// Returns `None` when the budget is spent or that delay is longer than
/// [`MAX_AUTO_RETRY_WAIT_SECS`].
pub(super) fn take_retry(attempts: &mut u32, provider_delay: Option<Duration>) -> Option<Duration> {
    if *attempts >= MAX_TRANSIENT_RETRIES {
        return None;
    }
    let wait = provider_delay
        .filter(|delay| !delay.is_zero())
        .unwrap_or_else(|| retry_backoff_delay(*attempts));
    if wait > Duration::from_secs(MAX_AUTO_RETRY_WAIT_SECS) {
        return None;
    }
    *attempts += 1;
    Some(wait)
}

/// Sleeps for `wait`, returning early with an error if `cancel` fires.
pub(super) async fn wait_before_retry(
    wait: Duration,
    cancel: &CancellationToken,
) -> Result<(), ProviderError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        () = tokio::time::sleep(wait) => Ok(()),
    }
}

/// Which failed requests may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryRule {
    /// Any failure that usually clears up on its own.
    Transient,
    /// Only answers which say that the server did not start. For requests where every
    /// attempt is a full charge, such as a picture: the headers arrive when the picture is
    /// done, so a gateway can answer 504 while the server is still drawing it.
    OnlyIfNotStarted,
    /// Like [`Self::OnlyIfNotStarted`], for services which do not document 529. There it can come
    /// from anything on the way, so it does not say that the search did not run.
    OnlyIfRefused,
}

impl RetryRule {
    /// `states_wait` tells whether the answer names a time to wait. A 503 without one can
    /// also come from a gateway that lost a server which was already working.
    pub(super) fn allows(self, status: u16, states_wait: bool) -> bool {
        match self {
            Self::Transient => is_transient_status(status),
            Self::OnlyIfNotStarted => match status {
                429 | 529 => true,
                503 => states_wait,
                _ => false,
            },
            Self::OnlyIfRefused => status == 429 || (status == 503 && states_wait),
        }
    }
}
