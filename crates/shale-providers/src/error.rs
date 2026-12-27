//! Secret-free provider error type and redaction helpers.
//!
//! Every [`ProviderError`] message is built from scrubbed text: API keys are
//! replaced with `[REDACTED]`, URL query strings are removed, and `reqwest`
//! errors are stripped of their URL before formatting.

use std::error::Error as StdError;

use serde_json::Value;
use shale_core::StreamErrorKind;
use shale_core::provider::{
    ProviderKind, SecretKey, is_quota_message_lower, is_rate_limit_message_lower,
};
pub use shale_core::provider::{
    is_quota_message, is_rate_limit_message, is_rate_limit_or_quota_message,
};
use thiserror::Error;

/// Maximum characters of an upstream error message surfaced to the user.
const MAX_MESSAGE_CHARS: usize = 600;

/// Placeholder substituted for any secret material.
pub const REDACTED: &str = "[REDACTED]";

/// Provider transport and protocol errors.
///
/// All variants carry only scrubbed, human-readable text and never contain API
/// keys, authorization headers, or URL query strings.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProviderError {
    /// The provider rejected or lacked credentials (HTTP 401/403 or equivalent).
    #[error("{message}")]
    Auth { message: String },

    /// The provider is rate limiting requests (HTTP 429 or equivalent).
    #[error("{message}{}", fmt_retry_after(*.retry_after_secs))]
    RateLimit {
        retry_after_secs: Option<u64>,
        message: String,
    },

    /// The request exceeded the model's context window or payload limit.
    #[error("{message}")]
    ContextLength { message: String },

    /// Any other non-success HTTP status or upstream error payload.
    #[error("{message} (HTTP {status})")]
    Http { status: u16, message: String },

    /// The provider is temporarily unavailable (HTTP 503, 529, or an in-band
    /// `overloaded_error`). `status` is `None` when the failure arrived inside
    /// an HTTP 200 event stream rather than as an HTTP status code.
    #[error("{}", fmt_overloaded(*.status, *.retry_after_secs, message))]
    Overloaded {
        status: Option<u16>,
        retry_after_secs: Option<u64>,
        message: String,
    },

    /// The provider configuration (base URL, model id, key format) is invalid.
    #[error("{0}")]
    InvalidConfig(String),

    /// Connection, TLS, DNS, timeout, or body transfer failure.
    #[error("{0}")]
    Network(String),

    /// The provider sent data that violates its wire protocol.
    #[error("{0}")]
    Protocol(String),

    /// The stream ended before the provider signalled completion.
    #[error("{0}")]
    Truncated(String),

    /// The request was cancelled by the caller.
    #[error("request cancelled")]
    Cancelled,
}

fn fmt_retry_after(secs: Option<u64>) -> String {
    secs.map(|s| format!(" (retry after {s}s)"))
        .unwrap_or_default()
}

fn fmt_overloaded(status: Option<u16>, retry_after_secs: Option<u64>, message: &str) -> String {
    let status_part = status
        .map(|code| format!(" (HTTP {code})"))
        .unwrap_or_default();
    format!(
        "{message}{status_part}{}",
        fmt_retry_after(retry_after_secs)
    )
}

/// Statuses that usually clear up on their own, so the request is worth repeating.
pub(crate) const fn is_transient_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

impl ProviderError {
    /// Builds the error for an upstream status that is not an auth failure,
    /// keeping the provider's requested wait where the status is transient. A
    /// wait of zero tells the user nothing, so it is dropped.
    pub(crate) fn from_upstream_status(
        status: u16,
        retry_after_secs: Option<u64>,
        message: String,
    ) -> Self {
        let retry_after_secs = retry_after_secs.filter(|&secs| secs > 0);
        match (status, retry_after_secs) {
            (429, _) => Self::RateLimit {
                retry_after_secs,
                message,
            },
            (_, Some(retry_after_secs)) if is_transient_status(status) => Self::Overloaded {
                status: Some(status),
                retry_after_secs: Some(retry_after_secs),
                message,
            },
            _ => Self::Http { status, message },
        }
    }

    /// Seconds the provider asked callers to wait before trying again.
    #[must_use]
    pub const fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimit {
                retry_after_secs, ..
            }
            | Self::Overloaded {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }

    /// Classifies this error for retry and automatic fallback decisions.
    #[must_use]
    pub fn class(&self) -> shale_core::ProviderErrorClass {
        use shale_core::ProviderErrorClass;
        match self {
            Self::Cancelled => ProviderErrorClass::Cancelled,
            Self::Protocol(_) => ProviderErrorClass::Protocol,
            Self::InvalidConfig(_) => ProviderErrorClass::InvalidRequest,
            Self::ContextLength { .. } => ProviderErrorClass::ContextTooLong,
            Self::Network(_) | Self::Truncated(_) | Self::Overloaded { .. } => {
                ProviderErrorClass::Transient
            }
            Self::RateLimit { .. } => ProviderErrorClass::RateLimit,
            Self::Auth { message } => {
                if is_content_policy_message(message) {
                    ProviderErrorClass::ContentPolicy
                } else {
                    ProviderErrorClass::Auth
                }
            }
            Self::Http { status, message } => {
                if *status == 429 {
                    ProviderErrorClass::RateLimit
                } else if is_transient_status(*status) {
                    ProviderErrorClass::Transient
                } else if *status == 402 {
                    ProviderErrorClass::Quota
                } else if is_content_policy_message(message) {
                    ProviderErrorClass::ContentPolicy
                } else if matches!(*status, 401 | 403) {
                    ProviderErrorClass::Auth
                } else if is_quota_message(message) {
                    ProviderErrorClass::Quota
                } else if is_context_too_long_message(message) {
                    ProviderErrorClass::ContextTooLong
                } else if is_rate_limit_message(message) {
                    ProviderErrorClass::RateLimit
                } else {
                    ProviderErrorClass::InvalidRequest
                }
            }
        }
    }

    /// Returns `true` for transient failures that may succeed on retry.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.class().is_transient()
    }

    /// Returns `true` when the provider rejected the request for exceeding its context limit.
    #[must_use]
    pub const fn is_context_length(&self) -> bool {
        matches!(self, Self::ContextLength { .. })
    }

    /// Returns `true` if the request was cancelled by the caller.
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Classifies this error into a structured [`StreamErrorKind`] for the UI and persistence.
    #[must_use]
    pub fn classify(
        &self,
        provider: Option<ProviderKind>,
        base_url: Option<&str>,
        is_local: bool,
    ) -> StreamErrorKind {
        match self {
            Self::Auth { message } => StreamErrorKind::Auth {
                provider,
                missing_key: message.contains("API key is not configured"),
            },
            Self::RateLimit {
                retry_after_secs, ..
            } => StreamErrorKind::RateLimited {
                retry_after_secs: *retry_after_secs,
            },
            Self::ContextLength { .. } => StreamErrorKind::ContextTooLong,
            Self::Overloaded {
                retry_after_secs, ..
            } => StreamErrorKind::Overloaded {
                retry_after_secs: *retry_after_secs,
            },
            Self::Network(_) => StreamErrorKind::Unreachable {
                base_url: sanitize_base_url(base_url),
                is_local,
            },
            Self::Truncated(_) => StreamErrorKind::Interrupted,
            Self::Http { status, message } => {
                let lower = message.to_ascii_lowercase();
                let is_quota = is_quota_message_lower(&lower);
                let rate_or_quota = is_quota || is_rate_limit_message_lower(&lower);
                if is_content_filter_message(message) {
                    StreamErrorKind::ContentFilter
                } else if *status == 429 || *status == 402 {
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    }
                } else if matches!(status, 500 | 502 | 503 | 504 | 529) {
                    StreamErrorKind::Overloaded {
                        retry_after_secs: None,
                    }
                } else if *status == 404 || is_model_not_found_message(message) {
                    StreamErrorKind::ModelNotFound
                } else if is_quota {
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    }
                } else if (*status == 413 && !rate_or_quota)
                    || is_context_length_lower(&lower, rate_or_quota)
                {
                    StreamErrorKind::ContextTooLong
                } else if rate_or_quota {
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    }
                } else if (400..500).contains(status) {
                    StreamErrorKind::ProviderRejected
                } else {
                    StreamErrorKind::Other
                }
            }
            Self::Protocol(message) => {
                let lower = message.to_ascii_lowercase();
                let is_quota = is_quota_message_lower(&lower);
                let rate_or_quota = is_quota || is_rate_limit_message_lower(&lower);
                if is_content_filter_message(message) {
                    StreamErrorKind::ContentFilter
                } else if is_model_not_found_message(message) {
                    StreamErrorKind::ModelNotFound
                } else if is_quota {
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    }
                } else if is_context_length_lower(&lower, rate_or_quota) {
                    StreamErrorKind::ContextTooLong
                } else if rate_or_quota {
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    }
                } else {
                    StreamErrorKind::ProviderRejected
                }
            }
            Self::InvalidConfig(_) | Self::Cancelled => StreamErrorKind::Other,
        }
    }
}

/// Returns only `scheme://host[:port]` from `base_url`, dropping userinfo, paths, and queries.
fn sanitize_base_url(base_url: Option<&str>) -> Option<String> {
    let raw = base_url?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    Some(match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

fn is_content_policy_message(message: &str) -> bool {
    if is_content_filter_message(message) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    [
        "content_policy",
        "content policy",
        "content_filter",
        "safety policy",
        "safety system",
        "moderation",
        "blocked by safety",
        "violates our usage policy",
        "policy violation",
        "refusal",
        "recitation",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Returns `true` when `message` describes a context-window or input token overflow,
/// ignoring ambiguous token-limit wording when rate-limit or quota cues are present.
#[must_use]
pub fn is_context_too_long_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if is_quota_message_lower(&lower) {
        return false;
    }
    let rate_or_quota = is_rate_limit_message_lower(&lower);
    if is_context_length_lower(&lower, rate_or_quota) {
        return true;
    }
    const CONTEXT_NEEDLES: &[&str] = &[
        "context length",
        "context window",
        "prompt too long",
        "maximum context",
    ];
    const AMBIGUOUS_NEEDLES: &[&str] =
        &["too many tokens", "token limit exceeded", "input exceeds"];
    CONTEXT_NEEDLES.iter().any(|needle| lower.contains(needle))
        || (!rate_or_quota
            && AMBIGUOUS_NEEDLES
                .iter()
                .any(|needle| lower.contains(needle)))
}

/// Result alias for `shale-providers`.
pub type ProviderResult<T> = Result<T, ProviderError>;

/// Scrubs secrets from arbitrary text.
///
/// - Replaces every occurrence of `secret` (when at least 4 bytes long).
/// - Removes query strings from embedded `http://` / `https://` URLs.
/// - Redacts tokens following `Bearer `, `key=`, `api_key=`, `api-key=`,
///   `api-key:`, `x-api-key:`, and `x-goog-api-key:`.
#[must_use]
pub fn redact(text: &str, secret: Option<&SecretKey>) -> String {
    let mut out = text.to_owned();
    if let Some(secret) = secret {
        let raw = secret.expose();
        if raw.len() >= 4 {
            out = out.replace(raw, REDACTED);
        }
    }
    out = strip_url_queries(&out);
    for marker in [
        "Bearer ",
        "bearer ",
        "key=",
        "api_key=",
        "apikey=",
        "api-key=",
        "x-api-key: ",
        "x-api-key:",
        "x-goog-api-key: ",
        "x-goog-api-key:",
        "api-key: ",
        "api-key:",
        "Api-Key: ",
        "Api-Key:",
    ] {
        out = redact_after_marker(&out, marker);
    }
    redact_known_key_prefixes(&out)
}

/// Replaces echoed API key tokens even when they do not match the configured secret.
fn redact_known_key_prefixes(text: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 8),
        ("sk-proj-", 8),
        ("sk-or-", 8),
        ("sk-", 10),
        ("AIza", 16),
        ("xai-", 12),
        ("gsk_", 12),
        ("pplx-", 12),
        ("hf_", 12),
    ];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut emitted = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let at_boundary = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
        if at_boundary {
            let tail = &text[i..];
            let matched = PREFIXES.iter().find_map(|(prefix, min_rest)| {
                let rest = tail.strip_prefix(prefix)?;
                let len = rest
                    .bytes()
                    .take_while(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'*' | b'.')
                    })
                    .count();
                let mut total = prefix.len() + len;
                let has_ellipsis = rest[len..].starts_with('…');
                if has_ellipsis {
                    total += '…'.len_utf8();
                }
                (len >= *min_rest || has_ellipsis).then_some(total)
            });
            if let Some(total) = matched {
                out.push_str(&text[emitted..i]);
                out.push_str(REDACTED);
                i += total;
                emitted = i;
                continue;
            }
        }
        i += 1;
    }
    if emitted == 0 {
        text.to_owned()
    } else {
        out.push_str(&text[emitted..]);
        out
    }
}

/// Removes embedded `userinfo@` and `?query`/`#fragment` portions of URLs embedded in `text`.
fn strip_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = ["https://", "http://"]
            .iter()
            .filter_map(|scheme| rest.find(scheme))
            .min();
        let Some(start) = next else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let url_part = &rest[start..];
        let end = url_part
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | '<' | ','))
            .unwrap_or(url_part.len());
        let url = &url_part[..end];
        let (base_part, had_query) = match url.find(['?', '#']) {
            Some(q) => (&url[..q], true),
            None => (url, false),
        };
        if let Some(scheme_end) = base_part.find("://") {
            let after_scheme = &base_part[scheme_end + 3..];
            let auth_end = after_scheme.find('/').unwrap_or(after_scheme.len());
            let authority = &after_scheme[..auth_end];
            if let Some(at_pos) = authority.rfind('@') {
                out.push_str(&base_part[..scheme_end + 3]);
                out.push_str(REDACTED);
                out.push('@');
                out.push_str(&authority[at_pos + 1..]);
                out.push_str(&after_scheme[auth_end..]);
            } else {
                out.push_str(base_part);
            }
        } else {
            out.push_str(base_part);
        }
        if had_query {
            out.push_str("?[REDACTED]");
        }
        rest = &url_part[end..];
    }
    out
}

/// Replaces the token following `marker` (up to whitespace/quote/`&`) with `[REDACTED]`.
fn redact_after_marker(text: &str, marker: &str) -> String {
    if !text.contains(marker) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(marker) {
        let value_start = pos + marker.len();
        out.push_str(&rest[..value_start]);
        let tail = &rest[value_start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '&' | ',' | ';' | ')'))
            .unwrap_or(tail.len());
        if end > 0 && !tail[..end].starts_with(REDACTED) {
            out.push_str(REDACTED);
        } else {
            out.push_str(&tail[..end]);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Truncates `text` to at most [`MAX_MESSAGE_CHARS`] characters on a char boundary.
pub(crate) fn truncate_message(text: &str) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(MAX_MESSAGE_CHARS) {
        Some((idx, _)) => format!("{}…", &trimmed[..idx]),
        None => trimmed.to_owned(),
    }
}

/// Removes `hyper-util` debug-formatted wrapper noise and platform `os error N` suffixes.
fn clean_transport_error(raw: &str, is_connect: bool) -> String {
    let lower = raw.to_ascii_lowercase();
    if is_connect && lower.contains("connection refused") {
        return "connection refused".to_owned();
    }
    let mut cleaned = strip_os_error_suffixes(raw);
    for noise in [
        "error sending request: ",
        "client error (Connect): ",
        "client error (SendRequest): ",
        "client error (Io): ",
        "tcp connect error: ",
    ] {
        cleaned = cleaned.replace(noise, "");
    }
    let parts: Vec<&str> = cleaned
        .split(": ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        "connection failed".to_owned()
    } else {
        parts.join(": ")
    }
}

/// Strips ` (os error <digits>)` segments from `text`.
fn strip_os_error_suffixes(text: &str) -> String {
    let marker = " (os error ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(marker) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + marker.len()..];
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 && after[digits_len..].starts_with(')') {
            rest = &after[digits_len + 1..];
        } else {
            out.push_str(marker);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Converts a `reqwest::Error` into a scrubbed [`ProviderError`].
///
/// The URL is dropped via [`reqwest::Error::without_url`] and the remaining
/// source chain is passed through [`redact`] and [`clean_transport_error`].
pub(crate) fn from_reqwest(
    err: reqwest::Error,
    provider: &str,
    secret: Option<&SecretKey>,
) -> ProviderError {
    let is_timeout = err.is_timeout();
    let is_builder = err.is_builder();
    let is_connect = err.is_connect();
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
    let scrubbed = redact(&chain, secret);
    let msg = truncate_message(&clean_transport_error(&scrubbed, is_connect));
    if is_builder {
        ProviderError::InvalidConfig(format!("{provider}: {msg}"))
    } else if is_timeout {
        ProviderError::Network(format!("{provider}: request timed out ({msg})"))
    } else {
        ProviderError::Network(format!("{provider}: {msg}"))
    }
}

/// Structured fields parsed from a provider's JSON error envelope.
#[derive(Default)]
struct ErrorDetails {
    message: Option<String>,
    error_type: Option<String>,
    error_code: Option<String>,
    error_status: Option<String>,
    error_reason: Option<String>,
}

fn extract_error_details(body: &str) -> ErrorDetails {
    let Ok(value) = serde_json::from_str::<Value>(body.trim()) else {
        return ErrorDetails::default();
    };
    let value = match &value {
        Value::Array(items) => match items.first() {
            Some(first) => first,
            None => return ErrorDetails::default(),
        },
        _ => &value,
    };
    let mut details = ErrorDetails::default();
    if let Some(err) = value.get("error") {
        match err {
            Value::String(s) if !s.trim().is_empty() => {
                details.message = Some(s.trim().to_owned());
                return details;
            }
            Value::Object(obj) => {
                details.error_type = obj.get("type").and_then(Value::as_str).map(str::to_owned);
                details.error_code = obj.get("code").and_then(Value::as_str).map(str::to_owned);
                details.error_status = obj.get("status").and_then(Value::as_str).map(str::to_owned);
                details.error_reason = obj
                    .get("details")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items
                            .iter()
                            .find_map(|item| item.get("reason").and_then(Value::as_str))
                    })
                    .map(str::to_owned);
                if let Some(Value::String(m)) = obj.get("message")
                    && !m.trim().is_empty()
                {
                    let message = m.trim();
                    // OpenRouter often names the reason only here, such as `invalid_image`:
                    // https://openrouter.ai/docs/api_reference/errors-and-debugging
                    let reason = obj
                        .get("metadata")
                        .and_then(|metadata| metadata.get("error_type"))
                        .and_then(Value::as_str)
                        .filter(|reason| !reason.is_empty() && !message.contains(reason));
                    details.message = Some(match reason {
                        Some(reason) => format!("{message} ({reason})"),
                        None => message.to_owned(),
                    });
                    return details;
                }
                if let Some(ref t) = details.error_type {
                    details.message = Some(t.clone());
                    return details;
                }
            }
            _ => {}
        }
    }
    for key in ["message", "detail", "error_description"] {
        if let Some(Value::String(m)) = value.get(key)
            && !m.trim().is_empty()
        {
            details.message = Some(m.trim().to_owned());
            return details;
        }
    }
    details
}

/// Best-effort extraction of a human-readable message from a provider error body.
///
/// Understands OpenAI/OpenRouter `{"error":{"message"}}`, Anthropic
/// `{"type":"error","error":{"type","message"}}`, Gemini
/// `{"error":{"code","message","status"}}`, Ollama `{"error":"..."}`, and
/// bare `{"message":"..."}` / `{"detail":"..."}` shapes.
#[must_use]
pub fn extract_error_message(body: &str) -> Option<String> {
    extract_error_details(body).message
}

fn is_auth_signal(
    error_type: Option<&str>,
    error_code: Option<&str>,
    error_status: Option<&str>,
    error_reason: Option<&str>,
    message: &str,
) -> bool {
    if matches!(
        error_type,
        Some("authentication_error" | "permission_error")
    ) || matches!(error_code, Some("invalid_api_key" | "authentication_error"))
        || matches!(error_status, Some("UNAUTHENTICATED" | "PERMISSION_DENIED"))
        || matches!(
            error_reason,
            Some("API_KEY_INVALID" | "API_KEY_EXPIRED" | "API_KEY_SERVICE_BLOCKED")
        )
    {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("api key not valid")
        || lower.contains("api_key_invalid")
        || lower.contains("incorrect api key")
        || lower.contains("invalid api key")
        || lower.contains("invalid x-api-key")
        || lower.contains("invalid_api_key")
}

fn is_rate_limit_signal(
    error_type: Option<&str>,
    error_code: Option<&str>,
    error_status: Option<&str>,
) -> bool {
    matches!(error_type, Some("rate_limit_error" | "insufficient_quota"))
        || matches!(
            error_code,
            Some("rate_limit_exceeded" | "insufficient_quota")
        )
        || matches!(error_status, Some("RESOURCE_EXHAUSTED"))
}

fn is_context_length_lower(lower: &str, rate_or_quota: bool) -> bool {
    lower.contains("context_length_exceeded")
        || lower.contains("model_context_window_exceeded")
        || lower.contains("context length exceeded")
        || lower.contains("context window exceeded")
        || lower.contains("maximum context length")
        || lower.contains("context size has been exceeded")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("maximum prompt length")
        || lower.contains("exceeds the context length")
        || lower.contains("longer than the context length")
        || lower.contains("exceeds the available context")
        || lower.contains("exceeds model context")
        || (lower.contains("context window")
            && (lower.contains("exceed") || lower.contains("full") || lower.contains("limit")))
        || (!rate_or_quota
            && ((lower.contains("input token count") && lower.contains("exceeds"))
                || lower.contains("exceeds the maximum number of tokens")
                || lower.contains("request exceeds the maximum")
                || lower.contains("token limit exceeded")
                || (lower.contains("too many tokens")
                    && (lower.contains("context")
                        || lower.contains("maximum")
                        || lower.contains("limit")))))
}

fn is_model_not_found_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("model_not_found")
        || lower.contains("not_found_error")
        || lower.contains("model not found")
        || (lower.contains("model") && lower.contains("does not exist"))
}

fn is_content_filter_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("content_policy_violation")
        || lower.contains("content filter")
        || lower.contains("content management policy")
        || lower.contains("safety filter")
        || lower.contains("prohibited_content")
}

fn is_context_length_code(code: Option<&str>, rate_or_quota: bool) -> bool {
    code.is_some_and(|raw| match raw.to_ascii_lowercase().as_str() {
        "context_length_exceeded"
        | "model_context_window_exceeded"
        | "prompt_too_long"
        | "context_window_exceeded" => true,
        "request_too_large" => !rate_or_quota,
        _ => false,
    })
}

/// Shared classifier for both HTTP error responses and in-band SSE error payloads.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_error_payload(
    provider: &str,
    status: Option<u16>,
    error_type: Option<&str>,
    error_code: Option<&str>,
    error_status: Option<&str>,
    error_reason: Option<&str>,
    raw_msg: &str,
    retry_after_secs: Option<u64>,
    secret: Option<&SecretKey>,
) -> ProviderError {
    let msg = truncate_message(&redact(raw_msg, secret));
    let formatted = format!("{provider}: {msg}");
    let wait = retry_after_secs.filter(|&secs| secs > 0);
    if matches!(status, Some(401 | 403))
        || is_auth_signal(error_type, error_code, error_status, error_reason, raw_msg)
    {
        return ProviderError::Auth { message: formatted };
    }
    if status == Some(402) {
        return ProviderError::from_upstream_status(402, wait, formatted);
    }
    if status == Some(429) || is_rate_limit_signal(error_type, error_code, error_status) {
        return ProviderError::RateLimit {
            retry_after_secs: wait,
            message: formatted,
        };
    }
    let lower = raw_msg.to_ascii_lowercase();
    let is_quota = is_quota_message_lower(&lower);
    let rate_or_quota = is_quota || is_rate_limit_message_lower(&lower);
    if !is_quota
        && ((status == Some(413) && !rate_or_quota)
            || is_context_length_code(error_type, rate_or_quota)
            || is_context_length_code(error_code, rate_or_quota)
            || is_context_length_code(error_status, rate_or_quota)
            || is_context_length_lower(&lower, rate_or_quota))
    {
        return ProviderError::ContextLength { message: formatted };
    }
    if matches!(error_type, Some("overloaded_error")) {
        return ProviderError::Overloaded {
            status,
            retry_after_secs: wait,
            message: formatted,
        };
    }
    if matches!(error_type, Some("not_found_error")) {
        return ProviderError::Http {
            status: status.unwrap_or(404),
            message: formatted,
        };
    }
    match status {
        Some(code) => ProviderError::from_upstream_status(code, wait, formatted),
        None => ProviderError::Protocol(formatted),
    }
}

/// Extracts Google-style `details[].reason` from an in-band JSON error object.
pub(crate) fn extract_error_reason(err_val: &Value) -> Option<&str> {
    err_val
        .get("details")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find_map(|item| item.get("reason").and_then(Value::as_str))
        })
}

/// Builds a scrubbed [`ProviderError`] for a non-success HTTP status.
pub(crate) fn status_error(
    provider: &str,
    status: u16,
    body: &str,
    retry_after_secs: Option<u64>,
    secret: Option<&SecretKey>,
) -> ProviderError {
    let details = extract_error_details(body);
    let raw = details.message.unwrap_or_else(|| {
        let trimmed = body.trim();
        if trimmed.is_empty() || trimmed.starts_with('<') {
            reqwest::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("request failed")
                .to_owned()
        } else {
            trimmed.to_owned()
        }
    });
    classify_error_payload(
        provider,
        Some(status),
        details.error_type.as_deref(),
        details.error_code.as_deref(),
        details.error_status.as_deref(),
        details.error_reason.as_deref(),
        &raw,
        retry_after_secs,
        secret,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_removes_secret_query_and_bearer() {
        let key = SecretKey::new("sk-test-SECRET-123456");
        let text = "error at https://api.example.com/v1/x?key=sk-test-SECRET-123456&alt=sse \
                    Authorization: Bearer abc.def key=zzz";
        let out = redact(text, Some(&key));
        assert!(!out.contains("sk-test-SECRET-123456"));
        assert!(!out.contains("alt=sse"));
        assert!(!out.contains("abc.def"));
        assert!(!out.contains("zzz"));
        assert!(out.contains("https://api.example.com/v1/x?[REDACTED]"));
    }

    #[test]
    fn extract_error_shapes() {
        assert_eq!(
            extract_error_message(r#"{"error":{"message":"bad key","type":"auth"}}"#).as_deref(),
            Some("bad key")
        );
        assert_eq!(
            extract_error_message(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            )
            .as_deref(),
            Some("Overloaded")
        );
        assert_eq!(
            extract_error_message(r#"{"error":"model not found"}"#).as_deref(),
            Some("model not found")
        );
        assert_eq!(
            extract_error_message(
                r#"[{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}]"#
            )
            .as_deref(),
            Some("quota")
        );
        assert_eq!(
            extract_error_message(
                r#"{"error":{"message":"Provider returned error","metadata":{"error_type":"invalid_image"}}}"#
            )
            .as_deref(),
            Some("Provider returned error (invalid_image)")
        );
        assert_eq!(extract_error_message("not json"), None);
    }

    #[test]
    fn status_error_classifies() {
        assert!(matches!(
            status_error("OpenAI", 401, "{}", None, None),
            ProviderError::Auth { .. }
        ));
        assert!(matches!(
            status_error("OpenAI", 429, "{}", Some(3), None),
            ProviderError::RateLimit {
                retry_after_secs: Some(3),
                ..
            }
        ));
        assert!(matches!(
            status_error("OpenAI", 500, "", None, None),
            ProviderError::Http { status: 500, .. }
        ));
        assert!(matches!(
            status_error("OpenAI", 503, "", Some(0), None),
            ProviderError::Http { status: 503, .. }
        ));
        assert!(matches!(
            status_error("OpenAI", 429, "{}", Some(0), None),
            ProviderError::RateLimit {
                retry_after_secs: None,
                ..
            }
        ));
    }

    #[test]
    fn recorded_provider_error_bodies_classify_consistently() {
        // OpenAI wrong key (HTTP 401) echoes key prefix and must redact it + drop stacked prefixes.
        let openai_401 = status_error(
            "OpenAI",
            401,
            r#"{"error":{"message":"Incorrect API key provided: sk-proj-SECRET1234567890abcd. You can find your API key at https://platform.openai.com/account/api-keys.","type":"invalid_request_error","code":"invalid_api_key"}}"#,
            None,
            None,
        );
        assert!(matches!(openai_401, ProviderError::Auth { .. }));
        assert_eq!(
            openai_401.classify(Some(ProviderKind::OpenAi), None, false),
            StreamErrorKind::Auth {
                provider: Some(ProviderKind::OpenAi),
                missing_key: false,
            }
        );
        let displayed = openai_401.to_string();
        assert!(displayed.starts_with("OpenAI: "), "{displayed}");
        assert!(!displayed.contains("sk-proj-"), "{displayed}");
        assert!(!displayed.contains("authentication failed:"), "{displayed}");
        assert!(displayed.contains(REDACTED), "{displayed}");

        // Gemini wrong key arrives as HTTP 400 INVALID_ARGUMENT with API_KEY_INVALID.
        let gemini_400_auth = status_error(
            "Google Gemini",
            400,
            r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#,
            None,
            None,
        );
        assert!(matches!(gemini_400_auth, ProviderError::Auth { .. }));
        assert_eq!(
            gemini_400_auth.classify(Some(ProviderKind::Google), None, false),
            StreamErrorKind::Auth {
                provider: Some(ProviderKind::Google),
                missing_key: false,
            }
        );

        // Context length exceeded across OpenAI, Anthropic (400 & 413), Gemini, and Ollama.
        for (label, status, body) in [
            (
                "OpenAI",
                400,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens.","code":"context_length_exceeded"}}"#,
            ),
            (
                "Anthropic",
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210345 tokens > 200000 maximum"}}"#,
            ),
            (
                "Anthropic",
                413,
                r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#,
            ),
            (
                "Google Gemini",
                400,
                r#"{"error":{"code":400,"message":"The input token count (2000000) exceeds the maximum number of tokens allowed (1048576)."}}"#,
            ),
            (
                "Ollama",
                400,
                r#"{"error":"request (9000 tokens) exceeds the available context size (4096 tokens)"}"#,
            ),
        ] {
            let err = status_error(label, status, body, None, None);
            assert!(
                matches!(err, ProviderError::ContextLength { .. }),
                "{label} {status}: {err:?}"
            );
            assert_eq!(
                err.classify(None, None, false),
                StreamErrorKind::ContextTooLong
            );
        }

        // max_tokens error must NOT be misclassified as ContextTooLong.
        let max_tok = status_error(
            "OpenAI",
            400,
            r#"{"error":{"message":"max_tokens: 64000 is too large for this model"}}"#,
            None,
            None,
        );
        assert!(matches!(max_tok, ProviderError::Http { status: 400, .. }));
        assert_eq!(
            max_tok.classify(Some(ProviderKind::OpenAi), None, false),
            StreamErrorKind::ProviderRejected
        );

        // Rate limited (429) with Retry-After puts provider first.
        let rate_429 = status_error(
            "OpenAI",
            429,
            r#"{"error":{"message":"Rate limit reached for gpt-4o"}}"#,
            Some(60),
            None,
        );
        assert_eq!(
            rate_429.to_string(),
            "OpenAI: Rate limit reached for gpt-4o (retry after 60s)"
        );
        assert_eq!(
            rate_429.classify(Some(ProviderKind::OpenAi), None, false),
            StreamErrorKind::RateLimited {
                retry_after_secs: Some(60)
            }
        );

        // Model not found (404) & content filter.
        let not_found = status_error(
            "Anthropic",
            404,
            r#"{"type":"error","error":{"type":"not_found_error","message":"model: nonexistent"}}"#,
            None,
            None,
        );
        assert_eq!(
            not_found.classify(Some(ProviderKind::Anthropic), None, false),
            StreamErrorKind::ModelNotFound
        );
        let filtered = status_error(
            "OpenAI",
            400,
            r#"{"error":{"message":"Your request was rejected as a result of content_policy_violation"}}"#,
            None,
            None,
        );
        assert_eq!(
            filtered.classify(Some(ProviderKind::OpenAi), None, false),
            StreamErrorKind::ContentFilter
        );

        // Anthropic in-band overloaded_error must not claim HTTP 529.
        let in_band_overloaded = classify_error_payload(
            "Anthropic",
            None,
            Some("overloaded_error"),
            None,
            None,
            None,
            "Overloaded",
            None,
            None,
        );
        assert_eq!(in_band_overloaded.to_string(), "Anthropic: Overloaded");
        assert!(!in_band_overloaded.to_string().contains("529"));
        assert_eq!(
            in_band_overloaded.classify(Some(ProviderKind::Anthropic), None, false),
            StreamErrorKind::Overloaded {
                retry_after_secs: None
            }
        );

        let http_503_overloaded = classify_error_payload(
            "Anthropic",
            Some(503),
            Some("overloaded_error"),
            None,
            None,
            None,
            "Overloaded",
            None,
            None,
        );
        assert!(
            matches!(
                http_503_overloaded,
                ProviderError::Overloaded {
                    status: Some(503),
                    retry_after_secs: None,
                    ..
                }
            ),
            "got {http_503_overloaded:?}"
        );
    }

    #[test]
    fn redact_handles_utf8_and_known_key_prefixes_and_truncates() {
        let text =
            "clé invalide — sk-ant-api03-ABCDEF1234567890 and AIzaSyA1B2C3D4E5F6G7H8I9 and sk-abc…";
        let out = redact(text, None);
        assert!(!out.contains("sk-ant-api03-"));
        assert!(!out.contains("AIzaSy"));
        assert!(!out.contains("sk-abc…"));
        assert!(out.contains("clé invalide — [REDACTED] and [REDACTED] and [REDACTED]"));

        let huge = "a".repeat(2000);
        let err = classify_error_payload(
            "OpenRouter",
            None,
            None,
            None,
            None,
            None,
            &huge,
            None,
            None,
        );
        assert!(err.to_string().chars().count() < 630, "{err}");
    }

    #[test]
    fn clean_transport_strips_hyper_debug_and_os_error_suffixes() {
        let raw = "error sending request: client error (Connect): tcp connect error: Connection refused (os error 61)";
        assert_eq!(clean_transport_error(raw, true), "connection refused");
        let dns = "error sending request: client error (Connect): dns error: failed to lookup address information (os error 8)";
        let cleaned = clean_transport_error(dns, true);
        assert!(!cleaned.contains("client error"), "{cleaned}");
        assert!(!cleaned.contains("os error"), "{cleaned}");
        assert_eq!(
            clean_transport_error(
                "client error (SendRequest): failed to reach 127.0.0.1:11434 and [::1]:11434",
                false
            ),
            "failed to reach 127.0.0.1:11434 and [::1]:11434"
        );
    }

    #[tokio::test]
    async fn connection_refused_reqwest_error_is_clean_and_classified_local() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);
        let url = format!("http://user:pass@{addr}/v1/chat/completions?key=secret123");
        let req_err = reqwest::Client::new()
            .get(&url)
            .send()
            .await
            .expect_err("closed port must refuse connection");
        let err = from_reqwest(req_err, "Ollama", None);
        let displayed = err.to_string();
        assert!(displayed.starts_with("Ollama: "), "{displayed}");
        assert!(!displayed.contains("client error"), "{displayed}");
        assert!(!displayed.contains("os error"), "{displayed}");
        assert!(!displayed.contains("secret123"), "{displayed}");
        assert!(!displayed.contains("pass"), "{displayed}");
        assert_eq!(
            err.classify(Some(ProviderKind::Ollama), Some(&url), true),
            StreamErrorKind::Unreachable {
                base_url: Some(format!("http://{addr}")),
                is_local: true,
            }
        );
    }

    #[test]
    fn context_length_classification_and_rate_limit_guard() {
        let openai = status_error(
            "OpenAI",
            400,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens.","code":"context_length_exceeded"}}"#,
            None,
            None,
        );
        assert!(openai.is_context_length());
        assert!(!openai.is_transient());

        let anthropic = status_error(
            "Anthropic",
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
            None,
            None,
        );
        assert!(anthropic.is_context_length());

        let gemini = status_error(
            "Google Gemini",
            400,
            r#"{"error":{"code":400,"message":"The input token count (10500) exceeds the maximum number of tokens allowed (8192).","status":"INVALID_ARGUMENT"}}"#,
            None,
            None,
        );
        assert!(gemini.is_context_length());

        let ollama = status_error(
            "Ollama",
            400,
            r#"{"error":"request (9000 tokens) exceeds the available context size (8192 tokens)"}"#,
            None,
            None,
        );
        assert!(ollama.is_context_length());

        // HTTP 429 TPM rate limits must NEVER be misclassified as ContextLength.
        let rate_limit = status_error(
            "OpenAI",
            429,
            r#"{"error":{"message":"Rate limit reached: too many tokens per min","type":"rate_limit_error"}}"#,
            Some(5),
            None,
        );
        assert!(!rate_limit.is_context_length());
        assert!(matches!(rate_limit, ProviderError::RateLimit { .. }));

        // Statusless SSE rate limits without an error code must also not match ContextLength.
        let statusless_tpm = classify_error_payload(
            "OpenAI",
            None,
            None,
            None,
            None,
            None,
            "Rate limit reached: too many tokens per min",
            None,
            None,
        );
        assert!(!statusless_tpm.is_context_length());
        assert!(matches!(statusless_tpm, ProviderError::Protocol(_)));
        assert_eq!(
            statusless_tpm.classify(None, None, false),
            StreamErrorKind::RateLimited {
                retry_after_secs: None,
            }
        );

        use shale_core::{ProviderErrorClass, should_fall_back};

        for status in [400, 413, 422] {
            for message in [
                "too many tokens per minute",
                "token limit exceeded for quota",
                "Request too large for gpt-4o in organization org-123 on tokens per min (TPM): Limit 30000, Requested 45000.",
                "input exceeds the rate limit of 30000 tokens per minute",
                "input exceeds quota",
                "Input token count (50000) exceeds rate limit of 30000 tokens per minute",
                "rate_limit_exceeded: token limit exceeded",
                "rate-limit exceeded: token limit exceeded",
                "RESOURCE_EXHAUSTED: token limit exceeded",
                "too many requests: token limit exceeded",
                "too many tokens per day",
            ] {
                let err = ProviderError::Http {
                    status,
                    message: message.into(),
                };
                assert_ne!(err.class(), ProviderErrorClass::ContextTooLong, "{err:?}");
                assert_eq!(err.class(), ProviderErrorClass::RateLimit, "{err:?}");
                assert!(should_fall_back(&err.class()), "{err:?}");
                assert_eq!(
                    err.classify(None, None, false),
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    },
                    "{err:?}"
                );

                let body = format!(r#"{{"error":{{"message":"{message}"}}}}"#);
                let parsed = status_error("Gateway", status, &body, None, None);
                assert!(
                    !parsed.is_context_length(),
                    "{status} {message}: {parsed:?}"
                );
                assert_ne!(
                    parsed.class(),
                    ProviderErrorClass::ContextTooLong,
                    "{status} {message}: {parsed:?}"
                );
                assert_eq!(
                    parsed.class(),
                    ProviderErrorClass::RateLimit,
                    "{status} {message}: {parsed:?}"
                );
                assert_eq!(
                    parsed.classify(None, None, false),
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    },
                    "{status} {message}: {parsed:?}"
                );
            }
        }

        // HTTP 413 with structured `type: "request_too_large"` and TPM cues must NOT become ContextLength.
        let tpm_413 = status_error(
            "Gateway",
            413,
            r#"{"error":{"type":"request_too_large","message":"Request too large for gpt-4o on tokens per min (TPM): Limit 30000, Requested 45000"}}"#,
            None,
            None,
        );
        assert!(!tpm_413.is_context_length(), "{tpm_413:?}");
        assert_eq!(tpm_413.class(), ProviderErrorClass::RateLimit);
        assert!(should_fall_back(&tpm_413.class()));
        assert_eq!(
            tpm_413.classify(None, None, false),
            StreamErrorKind::RateLimited {
                retry_after_secs: None,
            }
        );

        // HTTP 402 billing/credit exhaustion must NEVER return ContextLength and keeps Quota class.
        let http_402 = status_error(
            "OpenRouter",
            402,
            r#"{"error":{"message":"Insufficient credits: token limit exceeded"}}"#,
            None,
            None,
        );
        assert!(!http_402.is_context_length(), "{http_402:?}");
        assert_eq!(http_402.class(), ProviderErrorClass::Quota);
        assert!(!http_402.is_transient());
        assert!(should_fall_back(&http_402.class()));
        assert_eq!(
            http_402.classify(None, None, false),
            StreamErrorKind::RateLimited {
                retry_after_secs: None,
            }
        );

        // Explicit billing/credit/quota exhaustion on HTTP 400/413/422 keeps Quota class and RateLimited StreamErrorKind.
        for status in [400, 413, 422] {
            for message in [
                "quota exceeded: token limit exceeded",
                "Insufficient credits: too many tokens",
                "Your credit balance is too low: token limit exceeded",
                "Billing hard limit reached: token limit exceeded",
                "billing_not_active: input exceeds limit",
                "out of credits: token limit exceeded",
            ] {
                let err = ProviderError::Http {
                    status,
                    message: message.into(),
                };
                assert_eq!(err.class(), ProviderErrorClass::Quota, "{err:?}");
                assert!(!err.is_transient(), "{err:?}");
                assert!(should_fall_back(&err.class()), "{err:?}");
                assert_eq!(
                    err.classify(None, None, false),
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    },
                    "{err:?}"
                );

                let body = format!(r#"{{"error":{{"message":"{message}"}}}}"#);
                let parsed = status_error("Gateway", status, &body, None, None);
                assert!(
                    !parsed.is_context_length(),
                    "{status} {message}: {parsed:?}"
                );
                assert_eq!(
                    parsed.class(),
                    ProviderErrorClass::Quota,
                    "{status} {message}: {parsed:?}"
                );
                assert_eq!(
                    parsed.classify(None, None, false),
                    StreamErrorKind::RateLimited {
                        retry_after_secs: None,
                    },
                    "{status} {message}: {parsed:?}"
                );
            }
        }

        // Direct HTTP 429 also classifies as RateLimited.
        let direct_429 = ProviderError::Http {
            status: 429,
            message: "rate limited".into(),
        };
        assert_eq!(
            direct_429.classify(None, None, false),
            StreamErrorKind::RateLimited {
                retry_after_secs: None,
            }
        );

        // Genuine context-window token-limit wording without rate-limit/quota cues still matches.
        for status in [400, 413, 422] {
            for message in [
                "too many tokens",
                "token limit exceeded",
                "input exceeds maximum allowed length",
                "Input token count (200000) exceeds maximum allowed (128000)",
            ] {
                let err = ProviderError::Http {
                    status,
                    message: message.into(),
                };
                assert_eq!(err.class(), ProviderErrorClass::ContextTooLong, "{err:?}");
                assert!(!should_fall_back(&err.class()), "{err:?}");
            }
        }
    }

    #[test]
    fn error_class_and_is_transient_agree() {
        use shale_core::{ProviderErrorClass, should_fall_back};

        let cases = [
            (
                ProviderError::Http {
                    status: 529,
                    message: "Overloaded".into(),
                },
                ProviderErrorClass::Transient,
                true,
                true,
            ),
            (
                ProviderError::Overloaded {
                    status: Some(503),
                    retry_after_secs: Some(2),
                    message: "busy".into(),
                },
                ProviderErrorClass::Transient,
                true,
                true,
            ),
            (
                ProviderError::RateLimit {
                    retry_after_secs: Some(5),
                    message: "slow down".into(),
                },
                ProviderErrorClass::RateLimit,
                true,
                true,
            ),
            (
                ProviderError::Network("request timed out".into()),
                ProviderErrorClass::Transient,
                true,
                true,
            ),
            (
                ProviderError::Truncated("eof".into()),
                ProviderErrorClass::Transient,
                true,
                true,
            ),
            (
                ProviderError::Auth {
                    message: "invalid api key".into(),
                },
                ProviderErrorClass::Auth,
                false,
                true,
            ),
            (
                ProviderError::Http {
                    status: 401,
                    message: "unauthorized".into(),
                },
                ProviderErrorClass::Auth,
                false,
                true,
            ),
            (
                ProviderError::Http {
                    status: 402,
                    message: "payment required".into(),
                },
                ProviderErrorClass::Quota,
                false,
                true,
            ),
            (
                ProviderError::Http {
                    status: 400,
                    message: "Your credit balance is too low".into(),
                },
                ProviderErrorClass::Quota,
                false,
                true,
            ),
            (
                ProviderError::ContextLength {
                    message: "prompt is too long".into(),
                },
                ProviderErrorClass::ContextTooLong,
                false,
                false,
            ),
            (
                ProviderError::Http {
                    status: 400,
                    message: "context_length_exceeded: maximum context length".into(),
                },
                ProviderErrorClass::ContextTooLong,
                false,
                false,
            ),
            (
                ProviderError::Http {
                    status: 400,
                    message: "content_policy_violation".into(),
                },
                ProviderErrorClass::ContentPolicy,
                false,
                false,
            ),
            (
                ProviderError::Http {
                    status: 400,
                    message: "blocked by safety system".into(),
                },
                ProviderErrorClass::ContentPolicy,
                false,
                false,
            ),
            (
                ProviderError::Auth {
                    message: "blocked by safety filter".into(),
                },
                ProviderErrorClass::ContentPolicy,
                false,
                false,
            ),
            (
                ProviderError::InvalidConfig("bad url".into()),
                ProviderErrorClass::InvalidRequest,
                false,
                false,
            ),
            (
                ProviderError::Protocol("bad json".into()),
                ProviderErrorClass::Protocol,
                false,
                false,
            ),
            (
                ProviderError::Cancelled,
                ProviderErrorClass::Cancelled,
                false,
                false,
            ),
        ];

        for (err, expected_class, expected_transient, expected_fallback) in cases {
            assert_eq!(err.class(), expected_class, "{err:?}");
            assert_eq!(err.is_transient(), expected_transient, "{err:?}");
            assert_eq!(should_fall_back(&err.class()), expected_fallback, "{err:?}");
        }
    }

    #[test]
    fn redact_scrubs_azure_api_key_markers() {
        let raw = "api-key: unmatched-azure-key api-key:compactsecret Api-Key: mixedcase api-key=querysecret x-api-key: anthsecret";
        let out = redact(raw, None);
        for secret in [
            "unmatched-azure-key",
            "compactsecret",
            "mixedcase",
            "querysecret",
            "anthsecret",
        ] {
            assert!(!out.contains(secret), "leaked {secret} in `{out}`");
        }
        assert!(out.contains("api-key: [REDACTED]"), "{out}");
        assert!(out.contains("Api-Key: [REDACTED]"), "{out}");
        assert!(out.contains("api-key=[REDACTED]"), "{out}");
        assert!(out.contains("x-api-key: [REDACTED]"), "{out}");
        // Idempotent when run a second time.
        assert_eq!(redact(&out, None), out);
    }
}
