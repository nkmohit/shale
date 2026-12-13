//! Local SQLite + FTS5 persistence and secret storage for Shale.

use thiserror::Error;

/// Storage layer errors.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("core domain error: {0}")]
    Core(#[from] shale_core::CoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("secret store error: {0}")]
    SecretStore(String),
}

/// Result alias for `shale-store`.
pub type StoreResult<T> = Result<T, StoreError>;
