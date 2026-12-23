//! Domain error types for `shale-core`.

use thiserror::Error;

use crate::ids::{ConversationId, MessageId};

/// Result alias for `shale-core` operations.
pub type CoreResult<T> = Result<T, CoreError>;

/// Errors produced by pure domain operations in `shale-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Referenced message does not exist in the conversation tree.
    #[error("message not found: {0}")]
    MessageNotFound(MessageId),

    /// Referenced conversation does not exist.
    #[error("conversation not found: {0}")]
    ConversationNotFound(ConversationId),

    /// A message's parent does not belong to the conversation or is missing.
    #[error("parent message not found: {0}")]
    ParentNotFound(MessageId),

    /// A message belongs to a different conversation than the target tree.
    #[error("message {message_id} belongs to conversation {actual}, expected {expected}")]
    ConversationMismatch {
        message_id: MessageId,
        expected: ConversationId,
        actual: ConversationId,
    },

    /// A cycle was detected while validating or traversing a conversation tree.
    #[error("cycle detected in conversation tree at message {0}")]
    CycleDetected(MessageId),

    /// Invalid branch operation or out-of-range sibling index.
    #[error("invalid branch target for message {message_id}: {reason}")]
    InvalidBranchTarget {
        message_id: MessageId,
        reason: String,
    },

    /// Invalid multi-model arena configuration or column index.
    #[error("invalid arena configuration: {0}")]
    InvalidArenaConfig(String),

    /// Failed to parse or validate a theme JSON payload.
    #[error("invalid theme json: {0}")]
    InvalidThemeJson(String),

    /// Invalid hex color string.
    #[error("invalid color literal: {0}")]
    InvalidColor(String),

    /// Invalid provider configuration.
    #[error("invalid provider configuration: {0}")]
    InvalidProviderConfig(String),

    /// Invalid MCP server configuration.
    #[error("invalid MCP configuration: {0}")]
    InvalidMcpConfig(String),

    /// Secret storage backend is unavailable or failed.
    #[error("secret store unavailable: {0}")]
    SecretStoreUnavailable(String),

    /// There is no place to save a new secret, and the user declined to create
    /// one. Nothing was stored or changed.
    #[error("secret not saved: {0}")]
    SecretStorageDeclined(String),

    /// Requested secret account was not found.
    #[error("secret not found for account: {0}")]
    SecretNotFound(String),

    /// JSON serialization or deserialization failure.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}
