//! Error classification and automatic fallback policy for provider requests.

/// Upper bound on automatic fallback attempts per turn so misconfigured presets cannot spin.
pub const MAX_FALLBACK_ATTEMPTS: usize = 8;

/// Coarse classification of a provider error used to decide retries and automatic fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderErrorClass {
    /// Temporary upstream or transport failure (5xx, 529 overloaded, network, truncated stream).
    Transient,
    /// HTTP 429 rate limiting.
    RateLimit,
    /// Authentication or authorization failure (HTTP 401/403 or missing credentials).
    Auth,
    /// Exhausted billing quota or credits (HTTP 402 or upstream quota exhaustion).
    Quota,
    /// The request exceeded the model's context window or input token limit.
    ContextTooLong,
    /// A content-policy or safety filter refusal.
    ContentPolicy,
    /// Malformed configuration or non-retryable client request error (HTTP 400/404/422, etc.).
    InvalidRequest,
    /// Upstream violated the expected wire protocol.
    Protocol,
    /// Cancelled by the user or application shutdown.
    Cancelled,
}

impl ProviderErrorClass {
    /// Returns `true` for transient failures that may succeed on retry of the same request.
    #[must_use]
    pub const fn is_transient(self) -> bool {
        matches!(self, Self::Transient | Self::RateLimit)
    }
}

/// Returns whether a failure of `class` (before any output delta has been emitted) should
/// automatically fall back to the next configured backup model/provider.
///
/// Covers transient, rate-limit, auth, and quota errors. Never covers user cancellation,
/// content-policy refusals, context-length errors, invalid requests, or protocol errors.
#[must_use]
pub const fn should_fall_back(class: &ProviderErrorClass) -> bool {
    matches!(
        class,
        ProviderErrorClass::Transient
            | ProviderErrorClass::RateLimit
            | ProviderErrorClass::Auth
            | ProviderErrorClass::Quota
    )
}

/// Returns `true` when lowercased provider error text indicates exhausted billing credits or quota.
#[must_use]
pub fn is_quota_message_lower(lower: &str) -> bool {
    const QUOTA_NEEDLES: &[&str] = &[
        "insufficient_quota",
        "insufficient quota",
        "quota exceeded",
        "exceeded your current quota",
        "credit balance",
        "insufficient credits",
        "insufficient_credits",
        "out of credits",
        "billing_not_active",
        "billing hard limit",
    ];
    QUOTA_NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Returns `true` when provider error text indicates exhausted billing credits or quota.
#[must_use]
pub fn is_quota_message(message: &str) -> bool {
    is_quota_message_lower(&message.to_ascii_lowercase())
}

/// Returns `true` when lowercased provider error text contains rate-limit, throughput, or quota
/// cues (such as tokens per minute, requests per day, or quota limits) rather than a
/// context-window overflow.
#[must_use]
pub fn is_rate_limit_message_lower(lower: &str) -> bool {
    const RATE_LIMIT_NEEDLES: &[&str] = &[
        "rate limit",
        "rate_limit",
        "rate-limit",
        "resource_exhausted",
        "too many requests",
        "per min",
        "per sec",
        "per hour",
        "per day",
        "tpm",
        "rpm",
        "quota",
    ];
    RATE_LIMIT_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Returns `true` when provider error text contains rate-limit, throughput, or quota cues
/// (such as tokens per minute, requests per day, or quota limits) rather than a context-window
/// overflow.
#[must_use]
pub fn is_rate_limit_message(message: &str) -> bool {
    is_rate_limit_message_lower(&message.to_ascii_lowercase())
}

/// Returns `true` when lowercased provider error text indicates rate limiting, throughput caps,
/// or billing/credit quota exhaustion.
#[must_use]
pub fn is_rate_limit_or_quota_message_lower(lower: &str) -> bool {
    is_rate_limit_message_lower(lower) || is_quota_message_lower(lower)
}

/// Returns `true` when provider error text indicates rate limiting, throughput caps, or
/// billing/credit quota exhaustion.
#[must_use]
pub fn is_rate_limit_or_quota_message(message: &str) -> bool {
    is_rate_limit_or_quota_message_lower(&message.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_policy_allows_transient_rate_limit_auth_and_quota_only() {
        for class in [
            ProviderErrorClass::Transient,
            ProviderErrorClass::RateLimit,
            ProviderErrorClass::Auth,
            ProviderErrorClass::Quota,
        ] {
            assert!(should_fall_back(&class), "{class:?} should fall back");
        }
        for class in [
            ProviderErrorClass::ContextTooLong,
            ProviderErrorClass::ContentPolicy,
            ProviderErrorClass::InvalidRequest,
            ProviderErrorClass::Protocol,
            ProviderErrorClass::Cancelled,
        ] {
            assert!(!should_fall_back(&class), "{class:?} should not fall back");
        }
    }

    #[test]
    fn transient_classification_matches_retryable_classes() {
        assert!(ProviderErrorClass::Transient.is_transient());
        assert!(ProviderErrorClass::RateLimit.is_transient());
        for class in [
            ProviderErrorClass::Auth,
            ProviderErrorClass::Quota,
            ProviderErrorClass::ContextTooLong,
            ProviderErrorClass::ContentPolicy,
            ProviderErrorClass::InvalidRequest,
            ProviderErrorClass::Protocol,
            ProviderErrorClass::Cancelled,
        ] {
            assert!(!class.is_transient(), "{class:?} should not be transient");
        }
    }

    #[test]
    fn rate_limit_and_quota_predicates_cover_variants_without_false_positives() {
        for msg in [
            "Rate limit reached: too many tokens per min",
            "rate_limit_exceeded: token limit exceeded",
            "rate-limit exceeded: token limit exceeded",
            "RESOURCE_EXHAUSTED: token limit exceeded",
            "too many requests: token limit exceeded",
            "too many tokens per day",
            "Request too large for gpt-4o on tokens per min (TPM): Limit 30000, Requested 45000.",
            "request exceeds model rate limit (RPM)",
            "token limit exceeded for quota",
        ] {
            assert!(is_rate_limit_message(msg), "expected rate limit: {msg}");
            assert!(
                is_rate_limit_or_quota_message(msg),
                "expected rate_or_quota: {msg}"
            );
        }

        for msg in [
            "Insufficient credits: token limit exceeded",
            "Your credit balance is too low: token limit exceeded",
            "out of credits: too many tokens",
            "billing_not_active: token limit exceeded",
            "Billing hard limit reached: token limit exceeded",
            "quota exceeded: token limit exceeded",
            "insufficient_quota: too many tokens",
        ] {
            assert!(is_quota_message(msg), "expected quota: {msg}");
            assert!(
                is_rate_limit_or_quota_message(msg),
                "expected rate_or_quota: {msg}"
            );
        }

        for msg in [
            "This model's maximum context length is 128000 tokens.",
            "prompt is too long: 210345 tokens > 200000 maximum",
            "The input token count (2000000) exceeds the maximum number of tokens allowed (1048576).",
            "Request exceeds the maximum size",
            "too many tokens",
            "token limit exceeded",
        ] {
            assert!(!is_rate_limit_message(msg), "unexpected rate limit: {msg}");
            assert!(!is_quota_message(msg), "unexpected quota: {msg}");
            assert!(
                !is_rate_limit_or_quota_message(msg),
                "unexpected rate_or_quota: {msg}"
            );
        }
    }
}
