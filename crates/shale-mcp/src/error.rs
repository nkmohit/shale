//! Typed errors for the MCP client.

use thiserror::Error;

use crate::jsonrpc::RpcErrorObject;
use crate::protocol::{UNSUPPORTED_PROTOCOL_VERSION, parse_versions};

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

    /// The server and Shale have no protocol revision in common. Holds the
    /// revisions the server named.
    #[error(
        "unsupported MCP version: server only supports protocol {0}, which this version of Shale \
         cannot speak; update Shale or use a server release that supports {newest}",
        newest = crate::protocol::newest_modern_version()
    )]
    UnsupportedVersion(String),

    /// A modern server refused the requested revision and listed the ones it
    /// accepts. The client renegotiates before giving up.
    #[error("server rejected the protocol version; it supports: {}", supported.join(", "))]
    VersionRejected { supported: Vec<String> },

    #[error("MCP session expired")]
    SessionExpired,

    #[error("server requires authentication — add an Authorization header")]
    Unauthorized,

    #[error("server returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("response exceeds the {0} byte limit")]
    ResponseTooLarge(usize),
}

impl From<reqwest::Error> for McpError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.without_url().to_string())
    }
}

impl From<RpcErrorObject> for McpError {
    fn from(error: RpcErrorObject) -> Self {
        // The list is what makes the error actionable, so an error that merely
        // reuses the code stays an ordinary RPC error.
        if error.code == UNSUPPORTED_PROTOCOL_VERSION
            && let Some(supported) = error
                .data
                .as_ref()
                .and_then(|data| data.get("supported"))
                .and_then(parse_versions)
        {
            return Self::VersionRejected { supported };
        }
        Self::Rpc {
            code: error.code,
            message: error.message,
        }
    }
}

/// Result alias for `shale-mcp`.
pub type McpResult<T> = Result<T, McpError>;
