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
}
