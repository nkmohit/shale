//! Typed failures of the sync layer.

use thiserror::Error;

/// Reasons a sync run, or one remote change file, could not be processed.
///
/// Messages are shown to the user, so they say what to do next and never
/// contain key material.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("sync is turned off")]
    NotConfigured,

    #[error("the sync passphrase must have at least {0} characters")]
    WeakPassphrase(usize),

    #[error("the passphrase does not match the one used for this sync folder")]
    WrongPassphrase,

    #[error("the sync key is missing from the OS keychain; enter the passphrase again")]
    MissingKey,

    #[error("the sync folder is not available: {0}")]
    TargetUnavailable(String),

    #[error("the sync folder now belongs to a different sync setup; turn sync off and on again")]
    VaultMismatch,

    #[error("{file} is incomplete or damaged ({reason})")]
    CorruptFile { file: String, reason: String },

    #[error("{0} was written by a newer version of Shale; update Shale on this device")]
    Unsupported(String),
}
