//! Typed errors for the MCP client.

use thiserror::Error;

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

    /// A request was sent but its reply can no longer be received. The server
    /// may still be processing it, so it must not be sent again.
    #[error("response lost: {0}")]
    ResponseLost(String),

    #[error("request timed out after {0:?}")]
    Timeout(std::time::Duration),

    #[error("unsupported MCP version: server answered with `{0}`")]
    UnsupportedVersion(String),

    /// The server no longer knows the session, or its handshake was never
    /// completed. The request was not carried out, so it may be sent again.
    #[error("MCP session expired")]
    SessionExpired,

    /// The session expired and a new one could not be started, for example
    /// during a server outage. The request was not carried out, and the next
    /// one tries to start a session again.
    #[error("the request was not carried out: could not start a new MCP session: {0}")]
    SessionUnavailable(String),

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

/// Result alias for `shale-mcp`.
pub type McpResult<T> = Result<T, McpError>;
