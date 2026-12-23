//! Typed errors for the MCP client.

use thiserror::Error;

use crate::jsonrpc::{RpcErrorObject, codes};

/// MCP client and transport errors.
#[derive(Debug, Error)]
pub enum McpError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Transport-level HTTP failure. The request URL is stripped so query
    /// strings or embedded credentials are never surfaced.
    #[error("http error: {0}")]
    Http(String),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("json-rpc error ({code}): {message}")]
    Rpc { code: i64, message: String },

    /// The server needs the user to complete URL elicitations first
    /// (`-32042`). `data` is the untrusted `error.data` member.
    #[error("json-rpc error (-32042): {message}")]
    UrlElicitationRequired {
        message: String,
        data: Option<serde_json::Value>,
    },

    #[error("mcp protocol error: {0}")]
    Protocol(String),

    #[error("server not connected: {0}")]
    NotConnected(String),

    #[error("invalid server configuration: {0}")]
    InvalidConfig(String),

    #[error("failed to start `{command}`: {message}")]
    Spawn { command: String, message: String },

    #[error("connection closed: {0}")]
    Closed(String),

    #[error("request timed out after {0:?}")]
    Timeout(std::time::Duration),

    #[error("unsupported MCP version: server answered with `{0}`")]
    UnsupportedVersion(String),

    #[error("MCP session expired")]
    SessionExpired,

    #[error("server requires authentication — add an Authorization header")]
    Unauthorized,

    #[error("server returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("response exceeds the {0} byte limit")]
    ResponseTooLarge(usize),
}

impl From<RpcErrorObject> for McpError {
    fn from(err: RpcErrorObject) -> Self {
        if err.code == codes::URL_ELICITATION_REQUIRED {
            Self::UrlElicitationRequired {
                message: err.message,
                data: err.data,
            }
        } else {
            Self::Rpc {
                code: err.code,
                message: err.message,
            }
        }
    }
}

impl From<reqwest::Error> for McpError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.without_url().to_string())
    }
}

/// Result alias for `shale-mcp`.
pub type McpResult<T> = Result<T, McpError>;
