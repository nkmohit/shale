//! Transient HTTP retry/backoff, `Retry-After` parsing, bounded body reads, and SSE driving.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use shale_core::provider::SecretKey;
use tokio_util::sync::CancellationToken;

use crate::error::{ProviderError, from_reqwest, redact, status_error};
use crate::sse::{SseEvent, SseParser};
use crate::traits::{PartStream, StreamPart};

use super::client::{HardenedRequest, HttpSendError};
use super::{
    ERROR_BODY_TIMEOUT, INITIAL_RETRY_BACKOFF_MS, MAX_AUTO_RETRY_WAIT_SECS, MAX_ERROR_BODY_BYTES,
    MAX_JSON_BODY_BYTES, MAX_RETRY_AFTER_SECS, MAX_TRANSIENT_RETRIES,
};

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_month(mon: &str) -> Option<u8> {
    if mon.eq_ignore_ascii_case("jan") {
        Some(1)
    } else if mon.eq_ignore_ascii_case("feb") {
        Some(2)
    } else if mon.eq_ignore_ascii_case("mar") {
        Some(3)
    } else if mon.eq_ignore_ascii_case("apr") {
        Some(4)
    } else if mon.eq_ignore_ascii_case("may") {
        Some(5)
    } else if mon.eq_ignore_ascii_case("jun") {
        Some(6)
    } else if mon.eq_ignore_ascii_case("jul") {
        Some(7)
    } else if mon.eq_ignore_ascii_case("aug") {
        Some(8)
    } else if mon.eq_ignore_ascii_case("sep") {
        Some(9)
    } else if mon.eq_ignore_ascii_case("oct") {
        Some(10)
    } else if mon.eq_ignore_ascii_case("nov") {
        Some(11)
    } else if mon.eq_ignore_ascii_case("dec") {
        Some(12)
    } else {
        None
    }
}

fn is_short_weekday(s: &str) -> bool {
    ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .any(|d| s.eq_ignore_ascii_case(d))
}

fn is_long_weekday(s: &str) -> bool {
    [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ]
    .iter()
    .any(|d| s.eq_ignore_ascii_case(d))
}

fn parse_hms(s: &str) -> Option<(u8, u8, u8)> {
    let mut it = s.split(':');
    let h_s = it.next()?;
    let m_s = it.next()?;
    let s_s = it.next()?;
    if it.next().is_some() || h_s.len() != 2 || m_s.len() != 2 || s_s.len() != 2 {
        return None;
    }
    let h: u8 = h_s.parse().ok()?;
    let m: u8 = m_s.parse().ok()?;
    let sec: u8 = s_s.parse().ok()?;
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some((h, m, sec))
}

/// Converts a validated UTC Gregorian civil date/time (year >= 1970) to [`SystemTime`].
pub(super) fn utc_to_system_time(
    year: i64,
    month: u8,
    day: u8,
    hour: u8,
    min: u8,
    sec: u8,
) -> Option<SystemTime> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = u64::try_from(y.rem_euclid(400)).ok()?;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_i64 = era * 146_097 + i64::try_from(doe).ok()? - 719_468;
    let days = u64::try_from(days_i64).ok()?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3600 + u64::from(min) * 60 + u64::from(sec))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// Parses an RFC 9110 HTTP-date (IMF-fixdate, RFC 850, or `asctime` format).
pub(super) fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let parts: Vec<&str> = raw.split_ascii_whitespace().collect();
    match parts.as_slice() {
        // IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
        [dow, day_s, mon_s, year_s, hms_s, tz]
            if (tz.eq_ignore_ascii_case("gmt") || tz.eq_ignore_ascii_case("utc"))
                && dow.ends_with(',')
                && is_short_weekday(&dow[..dow.len() - 1])
                && year_s.len() == 4
                && (1..=2).contains(&day_s.len()) =>
        {
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let year: i64 = year_s.parse().ok()?;
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        // RFC 850: "Sunday, 06-Nov-94 08:49:37 GMT"
        [dow, dmy, hms_s, tz]
            if (tz.eq_ignore_ascii_case("gmt") || tz.eq_ignore_ascii_case("utc"))
                && dow.ends_with(',')
                && is_long_weekday(&dow[..dow.len() - 1]) =>
        {
            let mut it = dmy.split('-');
            let day_s = it.next()?;
            let mon_s = it.next()?;
            let yy_s = it.next()?;
            if it.next().is_some() || yy_s.len() != 2 || !(1..=2).contains(&day_s.len()) {
                return None;
            }
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let yy: i64 = yy_s.parse().ok()?;
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        // ANSI C asctime(): "Sun Nov  6 08:49:37 1994"
        [dow, mon_s, day_s, hms_s, year_s]
            if is_short_weekday(dow) && year_s.len() == 4 && (1..=2).contains(&day_s.len()) =>
        {
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let year: i64 = year_s.parse().ok()?;
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        _ => None,
    }
}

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

fn duration_to_ceil_secs(d: Duration) -> u64 {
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

fn retry_after_duration(headers: &HeaderMap) -> Option<Duration> {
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

fn is_transient_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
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

/// Reads at most `limit` bytes of a response body as lossy UTF-8 (best-effort).
pub(crate) async fn read_body_capped(mut resp: reqwest::Response, limit: usize) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = limit.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Reads at most `limit` bytes of an error response body as lossy UTF-8,
/// respecting `cancel` and an overall `timeout` deadline so a stalled error
/// response can never hang the request.
pub(super) async fn read_error_body_capped(
    mut resp: reqwest::Response,
    limit: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, ProviderError> {
    if limit == 0 {
        return if cancel.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            Ok(String::new())
        };
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            res = tokio::time::timeout_at(deadline, resp.chunk()) => match res {
                Ok(Ok(Some(bytes))) => bytes,
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
            },
        };
        let room = limit.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= limit {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a response body strictly up to `limit` bytes.
///
/// Mid-body transport errors propagate as [`ProviderError::Network`] via
/// [`from_reqwest`]. Responses exceeding `limit` fail with an explicit
/// [`ProviderError::Protocol`] size-limit error instead of truncating.
pub(super) async fn read_body_strict(
    mut resp: reqwest::Response,
    limit: usize,
    ctx: &ReqCtx<'_>,
) -> Result<Vec<u8>, ProviderError> {
    if let Some(len) = resp.content_length()
        && len > limit as u64
    {
        return Err(ProviderError::Protocol(format!(
            "{}: response body exceeds {limit} byte limit",
            ctx.label
        )));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| from_reqwest(e, ctx.label, ctx.secret))?
    {
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(ProviderError::Protocol(format!(
                "{}: response body exceeds {limit} byte limit",
                ctx.label
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Request context used for error labelling and scrubbing.
pub(crate) struct ReqCtx<'a> {
    pub label: &'a str,
    pub secret: Option<&'a SecretKey>,
}

/// Sends a request, mapping non-success statuses to scrubbed errors.
///
/// Retries transient HTTP statuses (`429`, `500`, `502`, `503`, `504`, `529`)
/// up to [`MAX_TRANSIENT_RETRIES`] times. Honours `Retry-After` /
/// `retry-after-ms` when present and at most [`MAX_AUTO_RETRY_WAIT_SECS`],
/// otherwise applies bounded exponential backoff with jitter. Both error-body
/// reads and retry sleeps respect `cancel`.
pub(crate) async fn send_request<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    let max_auto_wait = Duration::from_secs(MAX_AUTO_RETRY_WAIT_SECS);
    let mut attempt: u32 = 0;
    loop {
        let fut = make().send();
        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            result = fut => match result {
                Ok(resp) => resp,
                Err(HttpSendError::Preflight(err)) => {
                    return Err(ProviderError::Network(format!("{}: {err}", ctx.label)));
                }
                Err(HttpSendError::Transport(err)) => {
                    return Err(from_reqwest(err, ctx.label, ctx.secret));
                }
            },
        };
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let status_code = status.as_u16();
        let retry_after_dur = retry_after_duration(resp.headers());
        let retry_after = retry_after_dur.map(duration_to_ceil_secs);

        if attempt < MAX_TRANSIENT_RETRIES && is_transient_status(status_code) {
            let wait = match retry_after_dur {
                Some(d) if d <= max_auto_wait => Some(d),
                Some(_) => None,
                None => Some(retry_backoff_delay(attempt)),
            };
            if let Some(wait) = wait {
                drop(resp);
                attempt += 1;
                tracing::debug!(
                    provider = ctx.label,
                    status = status_code,
                    attempt,
                    wait_ms = wait.as_millis(),
                    "retrying transient HTTP error"
                );
                if !wait.is_zero() {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        () = tokio::time::sleep(wait) => {}
                    }
                } else if cancel.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                continue;
            }
        }

        let body =
            read_error_body_capped(resp, MAX_ERROR_BODY_BYTES, ERROR_BODY_TIMEOUT, cancel).await?;
        return Err(status_error(
            ctx.label,
            status_code,
            &body,
            retry_after,
            ctx.secret,
        ));
    }
}

/// Performs a GET and strictly reads and parses a capped JSON body, with status
/// mapping and network-error propagation.
pub(crate) async fn get_json<F>(
    make: F,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    let cancel = CancellationToken::new();
    let resp = send_request(make, ctx, &cancel).await?;
    let body = read_body_strict(resp, MAX_JSON_BODY_BYTES, ctx).await?;
    serde_json::from_slice(&body).map_err(|e| {
        ProviderError::Protocol(format!(
            "{}: invalid JSON in response ({})",
            ctx.label,
            redact(&e.to_string(), ctx.secret)
        ))
    })
}

/// Boxed stream of raw body bytes with errors already scrubbed.
pub(crate) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send>>;

/// Converts a response body into a scrubbed [`ByteStream`].
pub(crate) fn byte_stream(
    resp: reqwest::Response,
    label: &'static str,
    secret: Option<SecretKey>,
) -> ByteStream {
    Box::pin(
        resp.bytes_stream()
            .map(move |r| r.map_err(|e| from_reqwest(e, label, secret.as_ref()))),
    )
}

/// Control flow returned by an [`SseDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    Done,
}

/// Provider-specific translation of SSE events into [`StreamPart`]s.
pub(crate) trait SseDecoder: Send + 'static {
    /// Handles one SSE event. Returning `Flow::Done` ends the stream (the
    /// decoder must have emitted its final parts).
    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<Flow, ProviderError>;

    /// Called once at EOF if the decoder never returned `Flow::Done`.
    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError>;
}

struct DriveState<D> {
    bytes: ByteStream,
    parser: SseParser,
    decoder: D,
    cancel: CancellationToken,
    idle: Duration,
    label: &'static str,
    queue: VecDeque<StreamPart>,
    pending_err: Option<ProviderError>,
    done: bool,
    events: Vec<SseEvent>,
}

enum Step {
    Cancelled,
    IdleTimeout,
    Chunk(Option<Result<Bytes, ProviderError>>),
}

impl<D: SseDecoder> DriveState<D> {
    fn handle_events(&mut self) {
        let events = std::mem::take(&mut self.events);
        for ev in events {
            match self.decoder.on_event(ev, &mut self.queue) {
                Ok(Flow::Continue) => {}
                Ok(Flow::Done) => {
                    self.done = true;
                    return;
                }
                Err(e) => {
                    self.pending_err = Some(e);
                    self.done = true;
                    return;
                }
            }
        }
    }

    fn handle_eof(&mut self) {
        match self.parser.finish() {
            Ok(Some(ev)) => {
                self.events.push(ev);
                self.handle_events();
                if self.done {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                self.pending_err = Some(e);
                self.done = true;
                return;
            }
        }
        if let Err(e) = self.decoder.on_eof(&mut self.queue) {
            self.pending_err = Some(e);
        }
        self.done = true;
    }
}

/// Drives an SSE byte stream through `decoder`, yielding [`StreamPart`]s.
///
/// Ends after the decoder signals completion, at EOF, on the first error, on
/// cancellation (yielding [`ProviderError::Cancelled`]), or after `idle`
/// without bytes. Dropping the returned stream closes the connection.
pub(crate) fn drive_sse<D: SseDecoder>(
    bytes: ByteStream,
    decoder: D,
    cancel: CancellationToken,
    idle: Duration,
    label: &'static str,
) -> PartStream {
    let state = DriveState {
        bytes,
        parser: SseParser::new(),
        decoder,
        cancel,
        idle,
        label,
        queue: VecDeque::new(),
        pending_err: None,
        done: false,
        events: Vec::new(),
    };
    Box::pin(futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(part) = st.queue.pop_front() {
                return Some((Ok(part), st));
            }
            if let Some(err) = st.pending_err.take() {
                st.done = true;
                return Some((Err(err), st));
            }
            if st.done {
                return None;
            }
            let cancel = st.cancel.clone();
            let step = tokio::select! {
                biased;
                () = cancel.cancelled() => Step::Cancelled,
                r = tokio::time::timeout(st.idle, st.bytes.next()) => match r {
                    Ok(chunk) => Step::Chunk(chunk),
                    Err(_) => Step::IdleTimeout,
                },
            };
            match step {
                Step::Cancelled => {
                    st.queue.clear();
                    st.pending_err = Some(ProviderError::Cancelled);
                    st.done = true;
                }
                Step::IdleTimeout => {
                    st.pending_err = Some(ProviderError::Network(format!(
                        "{}: no data received for {}s",
                        st.label,
                        st.idle.as_secs()
                    )));
                    st.done = true;
                }
                Step::Chunk(Some(Ok(bytes))) => {
                    let mut events = std::mem::take(&mut st.events);
                    match st.parser.push_into(&bytes, &mut events) {
                        Ok(()) => {
                            st.events = events;
                            st.handle_events();
                        }
                        Err(e) => {
                            st.pending_err = Some(e);
                            st.done = true;
                        }
                    }
                }
                Step::Chunk(Some(Err(e))) => {
                    st.pending_err = Some(e);
                    st.done = true;
                }
                Step::Chunk(None) => st.handle_eof(),
            }
        }
    }))
}
