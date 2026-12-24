//! Typed errors for the MCP client.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use thiserror::Error;

use crate::jsonrpc::{RpcErrorObject, codes};
use crate::protocol::{
    UNSUPPORTED_PROTOCOL_VERSION, listed_versions, names_known_version, refuses_version,
};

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

    /// A request was sent but its reply can no longer be received. The server
    /// may still be processing it, so it must not be sent again.
    #[error("response lost: {0}")]
    ResponseLost(String),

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

    /// Another error whose text says that the protocol version is not
    /// supported, as legacy servers answer `initialize`. `supported` is empty
    /// if the server listed no versions. The client turns it back into
    /// [`Self::Rpc`] for every other request.
    #[error("json-rpc error ({code}): {message}")]
    InitializeVersionRefused {
        code: i64,
        message: String,
        supported: Vec<String>,
    },

    /// The server refused a tool call because it now speaks the other protocol
    /// era. The client has already reconnected, but the call was not repeated.
    #[error(
        "{0} (the server changed its protocol version; Shale has reconnected and did not repeat \
         the call, which was probably not carried out; check before calling the tool again)"
    )]
    EraChanged(String),

    /// The server no longer knows the session, or its handshake was never
    /// completed. The request was not carried out, so it may be sent again.
    #[error("MCP session expired")]
    SessionExpired,

    /// The session expired and a new one could not be started, for example
    /// during a server outage. The request was not carried out, and the next
    /// one tries to start a session again.
    #[error("the request was not carried out: could not start a new MCP session: {0}")]
    SessionUnavailable(String),

    #[error("server requires authentication — sign in or add an Authorization header")]
    Unauthorized,

    /// The access token lacks scopes the server needs for this request.
    #[error("server needs additional permission ({0}) — sign in again from Settings → MCP Servers")]
    InsufficientScope(String),

    /// OAuth sign-in or token refresh failure. Never contains a credential.
    #[error("sign-in failed: {0}")]
    Auth(String),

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
        // First, because the message and data are free text that may well name a
        // protocol version.
        if error.code == codes::URL_ELICITATION_REQUIRED {
            return Self::UrlElicitationRequired {
                message: error.message,
                data: error.data,
            };
        }
        // The list is what makes the error actionable, so an error that merely
        // reuses the code stays an ordinary RPC error.
        let listed = listed_versions(error.data.as_ref());
        if error.code == UNSUPPORTED_PROTOCOL_VERSION
            && let Some(supported) = listed
        {
            return Self::VersionRejected { supported };
        }
        if listed.as_deref().is_some_and(names_known_version)
            || refuses_version(&error.message)
            || error
                .data
                .as_ref()
                .is_some_and(|data| refuses_version(&data.to_string()))
        {
            return Self::InitializeVersionRefused {
                code: error.code,
                message: error.message,
                supported: listed.unwrap_or_default(),
            };
        }
        Self::Rpc {
            code: error.code,
            message: error.message,
        }
    }
}

/// Whether repeating a failed attempt to reach a server can help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// It may go away by itself, so it is worth a limited number of attempts.
    Temporary,
    /// The answer stays the same until the user or the server's owner changes
    /// something, so repeating the attempt only bothers the server.
    Final,
}

impl FailureKind {
    /// The one place that decides whether a background attempt is repeated. It
    /// has no catch-all for errors, so a new variant has to be sorted here.
    /// Which failed tool calls count toward disconnecting a server is a
    /// different question, answered by `CallHealth::of_error`.
    pub(crate) fn of_error(err: &McpError) -> Self {
        match err {
            // `Http` means that no connection could be made. `Auth` reaches this
            // point only when a token could not be refreshed for now: a sign-in
            // that has ended is `Unauthorized`.
            McpError::Http(_)
            | McpError::Auth(_)
            | McpError::Timeout(_)
            | McpError::ResponseLost(_)
            | McpError::SessionExpired
            | McpError::SessionUnavailable(_)
            | McpError::EraChanged(_) => Self::Temporary,
            McpError::HttpStatus { status, .. } => Self::of_status(*status),
            McpError::Unauthorized
            | McpError::InsufficientScope(_)
            | McpError::UnsupportedVersion(_)
            | McpError::VersionRejected { .. }
            | McpError::InitializeVersionRefused { .. }
            | McpError::Rpc { .. }
            | McpError::UrlElicitationRequired { .. }
            | McpError::Protocol(_)
            | McpError::Json(_)
            | McpError::ResponseTooLarge(_)
            | McpError::Closed(_)
            | McpError::NotConnected(_)
            | McpError::InvalidConfig(_)
            | McpError::Spawn { .. }
            | McpError::Io(_) => Self::Final,
        }
    }

    /// Sorts an HTTP status that is not a success.
    ///
    /// `404` is temporary because proxies answer it while the server behind
    /// them restarts. An address that moved for good looks the same, which is
    /// why temporary failures are repeated only a limited number of times.
    /// Redirects are final because they are never followed.
    pub(crate) fn of_status(status: u16) -> Self {
        match status {
            501 | 505 => Self::Final,
            404 | 408 | 409 | 425 | 429 | 500..=599 => Self::Temporary,
            _ => Self::Final,
        }
    }
}

impl McpError {
    /// Passes every text that can quote the server through `scrub`.
    pub(crate) fn scrubbed(self, scrub: impl Fn(&str) -> String) -> Self {
        match self {
            Self::Http(text) => Self::Http(scrub(&text)),
            Self::Rpc { code, message } => Self::Rpc {
                code,
                message: scrub(&message),
            },
            Self::Protocol(text) => Self::Protocol(scrub(&text)),
            Self::NotConnected(text) => Self::NotConnected(scrub(&text)),
            Self::InvalidConfig(text) => Self::InvalidConfig(scrub(&text)),
            Self::Spawn { command, message } => Self::Spawn {
                command,
                message: scrub(&message),
            },
            Self::Closed(text) => Self::Closed(scrub(&text)),
            Self::ResponseLost(text) => Self::ResponseLost(scrub(&text)),
            Self::UnsupportedVersion(text) => Self::UnsupportedVersion(scrub(&text)),
            Self::VersionRejected { supported } => Self::VersionRejected {
                supported: supported.iter().map(|text| scrub(text)).collect(),
            },
            Self::InitializeVersionRefused {
                code,
                message,
                supported,
            } => Self::InitializeVersionRefused {
                code,
                message: scrub(&message),
                supported: supported.iter().map(|text| scrub(text)).collect(),
            },
            // `data` holds the links the server asks for and is not logged or stored.
            Self::UrlElicitationRequired { message, data } => Self::UrlElicitationRequired {
                message: scrub(&message),
                data,
            },
            Self::EraChanged(text) => Self::EraChanged(scrub(&text)),
            Self::SessionUnavailable(text) => Self::SessionUnavailable(scrub(&text)),
            Self::InsufficientScope(text) => Self::InsufficientScope(scrub(&text)),
            Self::Auth(text) => Self::Auth(scrub(&text)),
            Self::HttpStatus { status, body } => Self::HttpStatus {
                status,
                body: scrub(&body),
            },
            // Their text cannot be replaced, only the whole error.
            Self::Io(_) | Self::Json(_) => {
                let text = self.to_string();
                let scrubbed = scrub(&text);
                if scrubbed == text {
                    self
                } else {
                    Self::Protocol(scrubbed)
                }
            }
            Self::Timeout(_)
            | Self::SessionExpired
            | Self::Unauthorized
            | Self::ResponseTooLarge(_) => self,
        }
    }

    /// Undoes the classification as [`Self::InitializeVersionRefused`].
    pub(crate) fn into_plain_rpc(self) -> Self {
        match self {
            Self::InitializeVersionRefused { code, message, .. } => Self::Rpc { code, message },
            other => other,
        }
    }

    /// Names the kind of error without any text from the server, which may
    /// repeat what the user entered in a form.
    pub(crate) fn kind_for_log(&self) -> String {
        match self {
            Self::HttpStatus { status, .. } => format!("HTTP status {status}"),
            Self::Rpc { code, .. } | Self::InitializeVersionRefused { code, .. } => {
                format!("JSON-RPC error {code}")
            }
            Self::Timeout(_) => "timed out".to_owned(),
            Self::Closed(_) | Self::NotConnected(_) => "connection closed".to_owned(),
            Self::Unauthorized => "not authorized".to_owned(),
            Self::SessionExpired | Self::SessionUnavailable(_) => "session expired".to_owned(),
            Self::Http(_) | Self::Io(_) | Self::ResponseLost(_) => "connection failed".to_owned(),
            _ => "unexpected answer".to_owned(),
        }
    }

    /// Explains to the user why Shale stopped reconnecting and what to do.
    pub(crate) fn stopped_message(&self) -> String {
        let reason = match self {
            // Without "the request was not carried out": there was no request
            // that the user knows of.
            Self::SessionUnavailable(reason) => {
                format!("could not start a new MCP session: {reason}")
            }
            other => other.to_string(),
        };
        let advice = match self {
            Self::Unauthorized => {
                "Sign in, or check the server's credentials and turn it off and on again"
            }
            Self::HttpStatus { status: 403, .. } => {
                "Check the server's credentials, then turn it off and on again"
            }
            Self::InsufficientScope(_) => "Then turn the server off and on again",
            Self::UnsupportedVersion(_) => {
                "Update Shale or the server, then turn the server off and on again"
            }
            err if FailureKind::of_error(err) == FailureKind::Temporary => {
                "The next tool call tries again, or turn the server off and on again. \
                 If this persists, check its address"
            }
            _ => "Check the server's address and settings, then turn it off and on again",
        };
        format!("disconnected: {reason}. {advice}")
    }
}

/// Result alias for `shale-mcp`.
pub type McpResult<T> = Result<T, McpError>;

/// Decides how much of a server's errors the log may show. Clones share the
/// decision, so that every task of one connection follows it.
#[derive(Debug, Clone, Default)]
pub(crate) struct ErrorLogPolicy {
    withhold_server_text: Arc<AtomicBool>,
}

impl ErrorLogPolicy {
    /// From now on the server's own text stays out of the log.
    pub(crate) fn withhold_server_text(&self) {
        self.withhold_server_text.store(true, Ordering::Relaxed);
    }

    /// Whether the server's own text stays out of the log.
    pub(crate) fn withholds_server_text(&self) -> bool {
        self.withhold_server_text.load(Ordering::Relaxed)
    }

    /// Describes `err` for the log.
    pub(crate) fn loggable(&self, err: &McpError) -> String {
        if self.withhold_server_text.load(Ordering::Relaxed) {
            err.kind_for_log()
        } else {
            err.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn every_status_code_is_final_or_temporary() {
        let temporary = |status: u16| match status {
            404 | 408 | 409 | 425 | 429 => true,
            501 | 505 => false,
            other => (500..600).contains(&other),
        };
        for status in 100..=999 {
            let expected = if temporary(status) {
                FailureKind::Temporary
            } else {
                FailureKind::Final
            };
            assert_eq!(FailureKind::of_status(status), expected, "{status}");
            let err = McpError::HttpStatus {
                status,
                body: String::new(),
            };
            assert_eq!(FailureKind::of_error(&err), expected, "{status}");
        }
        for refusal in [301, 308, 400, 401, 403, 405, 410] {
            assert_eq!(FailureKind::of_status(refusal), FailureKind::Final);
        }
    }

    #[test]
    fn log_text_never_contains_server_text() {
        let answer = || "hunter2".to_owned();
        for err in [
            McpError::HttpStatus {
                status: 422,
                body: answer(),
            },
            McpError::Rpc {
                code: -32602,
                message: answer(),
            },
            McpError::UrlElicitationRequired {
                message: answer(),
                data: None,
            },
            McpError::Protocol(answer()),
            McpError::Closed(answer()),
            McpError::EraChanged(answer()),
            McpError::SessionUnavailable(answer()),
        ] {
            assert!(!err.kind_for_log().contains("hunter2"), "{err:?}");
        }
        let refused = McpError::HttpStatus {
            status: 422,
            body: answer(),
        };
        assert_eq!(refused.kind_for_log(), "HTTP status 422");
    }

    #[test]
    fn a_page_to_visit_is_recognized_before_a_version_refusal() {
        // The free text would otherwise read as a refused protocol version.
        let err = McpError::from(RpcErrorObject {
            code: codes::URL_ELICITATION_REQUIRED,
            message: "Unsupported protocol version".to_owned(),
            data: Some(serde_json::json!({"supported": ["2025-11-25"]})),
        });
        assert!(
            matches!(err, McpError::UrlElicitationRequired { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn every_error_is_final_or_temporary() {
        use FailureKind::{Final, Temporary};
        let text = || "x".to_owned();
        let json = serde_json::from_str::<u8>("x").unwrap_err();
        let table = [
            (McpError::Http(text()), Temporary),
            (McpError::Timeout(Duration::from_secs(1)), Temporary),
            (McpError::ResponseLost(text()), Temporary),
            (McpError::SessionExpired, Temporary),
            (McpError::SessionUnavailable(text()), Temporary),
            (McpError::Auth(text()), Temporary),
            (McpError::Unauthorized, Final),
            (McpError::InsufficientScope(text()), Final),
            (McpError::UnsupportedVersion(text()), Final),
            (McpError::VersionRejected { supported: vec![] }, Final),
            (
                McpError::InitializeVersionRefused {
                    code: -32602,
                    message: text(),
                    supported: vec![],
                },
                Final,
            ),
            (McpError::EraChanged(text()), Temporary),
            (
                McpError::Rpc {
                    code: -32603,
                    message: text(),
                },
                Final,
            ),
            (
                McpError::UrlElicitationRequired {
                    message: text(),
                    data: None,
                },
                Final,
            ),
            (McpError::Protocol(text()), Final),
            (McpError::Json(json), Final),
            (McpError::ResponseTooLarge(1), Final),
            (McpError::Closed(text()), Final),
            (McpError::NotConnected(text()), Final),
            (McpError::InvalidConfig(text()), Final),
            (
                McpError::Spawn {
                    command: text(),
                    message: text(),
                },
                Final,
            ),
            (McpError::Io(std::io::Error::other("x")), Final),
        ];
        for (err, expected) in table {
            assert_eq!(FailureKind::of_error(&err), expected, "{err:?}");
        }
    }
}
