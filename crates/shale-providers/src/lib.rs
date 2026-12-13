//! Streaming multi-provider LLM client implementations for Shale.

use thiserror::Error;

/// Provider transport and protocol errors.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid endpoint url: {0}")]
    InvalidUrl(#[from] url::ParseError),

    #[error("authentication failed for provider {provider}: {message}")]
    Auth { provider: String, message: String },

    #[error("provider returned status {status}: {message}")]
    Api { status: u16, message: String },

    #[error("stream interrupted: {0}")]
    Stream(String),

    #[error("request cancelled")]
    Cancelled,
}

/// Result alias for `shale-providers`.
pub type ProviderResult<T> = Result<T, ProviderError>;
