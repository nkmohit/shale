//! Secret-free provider error type and redaction helpers.
//!
//! Every [`ProviderError`] message is built from scrubbed text: API keys are
//! replaced with `[REDACTED]`, URL query strings are removed, and `reqwest`
//! errors are stripped of their URL before formatting.

use std::error::Error as StdError;

use serde_json::Value;
use shale_core::provider::SecretKey;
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
    /// The provider rejected the credentials (HTTP 401/403 or equivalent).
    #[error("authentication failed: {message}")]
    Auth { message: String },

    /// The provider is rate limiting requests (HTTP 429 or equivalent).
    #[error("rate limited{}: {message}", fmt_retry_after(*.retry_after_secs))]
    RateLimit {
        retry_after_secs: Option<u64>,
        message: String,
    },

    /// Any other non-success HTTP status or upstream error payload.
    #[error("HTTP {status}: {message}")]
    Http { status: u16, message: String },

    /// The provider is temporarily unavailable (HTTP 503, 529 or a similar
    /// transient status) and said how long to wait. Without a stated wait the
    /// same statuses are reported as [`ProviderError::Http`].
    #[error("HTTP {status}{}: {message}", fmt_retry_after(Some(*.retry_after_secs)))]
    Overloaded {
        status: u16,
        retry_after_secs: u64,
        message: String,
    },

    /// The provider configuration (base URL, model id, key format) is invalid.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Connection, TLS, DNS, timeout, or body transfer failure.
    #[error("network error: {0}")]
    Network(String),

    /// The provider sent data that violates its wire protocol.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// The stream ended before the provider signalled completion.
    #[error("response truncated: {0}")]
    Truncated(String),

    /// The request was cancelled by the caller.
    #[error("request cancelled")]
    Cancelled,
}

fn fmt_retry_after(secs: Option<u64>) -> String {
    secs.map(|s| format!(" (retry after {s}s)"))
        .unwrap_or_default()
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
                status,
                retry_after_secs,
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
            } => *retry_after_secs,
            Self::Overloaded {
                retry_after_secs, ..
            } => Some(*retry_after_secs),
            _ => None,
        }
    }

    /// Returns `true` for transient failures that may succeed on retry.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::RateLimit { .. }
            | Self::Overloaded { .. }
            | Self::Network(_)
            | Self::Truncated(_) => true,
            Self::Http { status, .. } => is_transient_status(*status),
            _ => false,
        }
    }

    /// Returns `true` if the request was cancelled by the caller.
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

/// Result alias for `shale-providers`.
pub type ProviderResult<T> = Result<T, ProviderError>;

/// Scrubs secrets from arbitrary text.
///
/// - Replaces every occurrence of `secret` (when at least 4 bytes long).
/// - Removes query strings from embedded `http://` / `https://` URLs.
/// - Redacts tokens following `Bearer `, `key=`, `api_key=` and `x-api-key:`.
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
        "x-api-key: ",
        "x-api-key:",
        "x-goog-api-key: ",
        "x-goog-api-key:",
    ] {
        out = redact_after_marker(&out, marker);
    }
    out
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

/// Converts a `reqwest::Error` into a scrubbed [`ProviderError`].
///
/// The URL is dropped via [`reqwest::Error::without_url`] and the remaining
/// source chain is passed through [`redact`].
pub(crate) fn from_reqwest(
    err: reqwest::Error,
    provider: &str,
    secret: Option<&SecretKey>,
) -> ProviderError {
    let is_timeout = err.is_timeout();
    let is_builder = err.is_builder();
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
    let msg = truncate_message(&redact(&chain, secret));
    if is_builder {
        ProviderError::InvalidConfig(format!("{provider}: {msg}"))
    } else if is_timeout {
        ProviderError::Network(format!("{provider}: request timed out ({msg})"))
    } else {
        ProviderError::Network(format!("{provider}: {msg}"))
    }
}

/// Best-effort extraction of a human-readable message from a provider error body.
///
/// Understands OpenAI/OpenRouter `{"error":{"message"}}`, Anthropic
/// `{"type":"error","error":{"type","message"}}`, Gemini
/// `{"error":{"code","message","status"}}`, Ollama `{"error":"..."}`, and
/// bare `{"message":"..."}` / `{"detail":"..."}` shapes.
#[must_use]
pub fn extract_error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    let value = match &value {
        Value::Array(items) => items.first()?.clone(),
        _ => value,
    };
    if let Some(err) = value.get("error") {
        match err {
            Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_owned()),
            Value::Object(obj) => {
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
                    return Some(match reason {
                        Some(reason) => format!("{message} ({reason})"),
                        None => message.to_owned(),
                    });
                }
                if let Some(Value::String(t)) = obj.get("type") {
                    return Some(t.clone());
                }
            }
            _ => {}
        }
    }
    for key in ["message", "detail", "error_description"] {
        if let Some(Value::String(m)) = value.get(key)
            && !m.trim().is_empty()
        {
            return Some(m.trim().to_owned());
        }
    }
    None
}

/// Builds a scrubbed [`ProviderError`] for a non-success HTTP status.
pub(crate) fn status_error(
    provider: &str,
    status: u16,
    body: &str,
    retry_after_secs: Option<u64>,
    secret: Option<&SecretKey>,
) -> ProviderError {
    let raw = extract_error_message(body).unwrap_or_else(|| {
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
    let msg = truncate_message(&redact(&raw, secret));
    match status {
        401 | 403 => ProviderError::Auth {
            message: format!("{provider}: HTTP {status}: {msg} (check API key)"),
        },
        _ => ProviderError::from_upstream_status(
            status,
            retry_after_secs,
            format!("{provider}: {msg}"),
        ),
    }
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
}
