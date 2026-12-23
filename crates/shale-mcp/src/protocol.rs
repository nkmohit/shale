//! Protocol revisions Shale speaks and the rules for choosing between them.
//!
//! MCP has two incompatible eras. *Legacy* revisions (`2025-11-25` and earlier)
//! open a session with an `initialize` handshake. *Modern* revisions
//! (`2026-07-28` and later) have no handshake: each request names its protocol
//! version and client capabilities in `params._meta`. [`crate::McpClient`]
//! speaks both and detects which one a server implements.

use serde_json::{Map, Value, json};

use crate::error::{McpError, McpResult};
use crate::output::truncate_utf8;
use crate::transport::TransportBinding;

/// Modern (handshake-free) revisions the client can speak, oldest first.
pub const MODERN_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28"];

/// Newest legacy revision whose client requirements are met on every transport.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Legacy revisions accepted from `initialize` on every transport, oldest first.
///
/// `2025-11-25` is missing because over Streamable HTTP it requires clients to
/// honor the SSE `retry` field and poll for the rest of a response, which
/// [`crate::http::HttpTransport`] does not do.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", PROTOCOL_VERSION];
/// Legacy revisions accepted from `initialize` over stdio, oldest first. The
/// unmet `2025-11-25` requirement concerns HTTP only, so stdio can offer it.
pub const STDIO_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", PROTOCOL_VERSION, "2025-11-25"];

pub(crate) const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// Error codes that only a modern server emits.
pub(crate) const HEADER_MISMATCH: i64 = -32020;
const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;
pub(crate) const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// Bounds on the server-controlled version list kept from an error or a
/// `server/discover` result.
const MAX_ADVERTISED_VERSIONS: usize = 32;
const MAX_VERSION_BYTES: usize = 32;

/// Whether `version` is a modern revision this client speaks.
pub(crate) fn is_modern_version(version: &str) -> bool {
    MODERN_PROTOCOL_VERSIONS.contains(&version)
}

/// Whether a JSON-RPC error code identifies the sender as a modern server.
pub(crate) fn is_modern_error_code(code: i64) -> bool {
    matches!(
        code,
        HEADER_MISMATCH | MISSING_REQUIRED_CLIENT_CAPABILITY | UNSUPPORTED_PROTOCOL_VERSION
    )
}

/// Legacy revisions the client may negotiate over `binding`, oldest first.
pub(crate) fn legacy_versions(binding: TransportBinding) -> &'static [&'static str] {
    match binding {
        TransportBinding::Stdio => STDIO_PROTOCOL_VERSIONS,
        TransportBinding::StreamableHttp => SUPPORTED_PROTOCOL_VERSIONS,
    }
}

/// Newest legacy revision to request in `initialize`.
pub(crate) fn newest_legacy_version(binding: TransportBinding) -> &'static str {
    legacy_versions(binding)
        .last()
        .copied()
        .unwrap_or(PROTOCOL_VERSION)
}

/// Newest modern revision, used for the first request to an unknown server.
pub(crate) fn newest_modern_version() -> &'static str {
    MODERN_PROTOCOL_VERSIONS.last().copied().unwrap_or_default()
}

/// Newest version in `ours` (oldest first) that the server also offers.
pub(crate) fn newest_mutual(ours: &[&'static str], offered: &[String]) -> Option<&'static str> {
    ours.iter()
        .rev()
        .find(|ours| offered.iter().any(|theirs| theirs == *ours))
        .copied()
}

/// Reads a server-controlled array of version strings, dropping entries that
/// could not be a version so they never reach an error message.
pub(crate) fn parse_versions(value: &Value) -> Option<Vec<String>> {
    Some(
        value
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .filter(|v| {
                !v.is_empty()
                    && v.len() <= MAX_VERSION_BYTES
                    && v.bytes().all(|b| b.is_ascii_graphic())
            })
            .take(MAX_ADVERTISED_VERSIONS)
            .map(str::to_owned)
            .collect(),
    )
}

/// Final error for a server that shares no protocol version with Shale.
pub(crate) fn no_common_version(offered: &[String]) -> McpError {
    McpError::UnsupportedVersion(if offered.is_empty() {
        "(unspecified)".to_owned()
    } else {
        offered.join(", ")
    })
}

/// Adds the `_meta` fields every modern request must carry, keeping existing
/// params and `_meta` entries.
pub(crate) fn with_request_meta(params: Option<Value>, version: &str) -> Value {
    let mut params = match params {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let meta = params.entry("_meta").or_insert_with(|| json!({}));
    if !meta.is_object() {
        *meta = json!({});
    }
    meta[META_PROTOCOL_VERSION] = json!(version);
    meta[META_CLIENT_INFO] = client_info();
    // Shale offers no sampling, roots, elicitation or extensions.
    meta[META_CLIENT_CAPABILITIES] = json!({});
    Value::Object(params)
}

/// Protocol version a request declares in `_meta`; `None` for legacy requests.
pub(crate) fn declared_version(params: Option<&Value>) -> Option<&str> {
    params?.get("_meta")?.get(META_PROTOCOL_VERSION)?.as_str()
}

/// Name and version Shale reports to servers.
pub(crate) fn client_info() -> Value {
    json!({"name": "shale", "version": env!("CARGO_PKG_VERSION")})
}

/// How a modern server finished a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultType {
    Complete,
    InputRequired,
}

/// Classifies a modern result. A missing `resultType` means `"complete"`, and
/// an unknown value makes the result invalid.
pub(crate) fn result_type(result: &Value) -> McpResult<ResultType> {
    match result.get("resultType") {
        None => Ok(ResultType::Complete),
        Some(Value::String(kind)) if kind == "complete" => Ok(ResultType::Complete),
        Some(Value::String(kind)) if kind == "input_required" => Ok(ResultType::InputRequired),
        Some(other) => Err(McpError::Protocol(format!(
            "server returned an unknown `resultType`: {}",
            truncate_utf8(&other.to_string(), 64)
        ))),
    }
}

/// The parts of a `server/discover` result the client uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Discovery {
    pub supported: Vec<String>,
    pub server_name: Option<String>,
    pub supports_tools: bool,
}

impl Discovery {
    /// Returns `None` if `result` is not a `DiscoverResult`. Some legacy
    /// servers answer unknown methods with an empty result, so success alone
    /// does not prove that a server is modern.
    pub fn parse(result: &Value) -> Option<Self> {
        if result_type(result).ok()? != ResultType::Complete {
            return None;
        }
        Some(Self {
            supported: parse_versions(result.get("supportedVersions")?)?,
            server_name: result
                .get("_meta")
                .and_then(|meta| meta.get(META_SERVER_INFO))
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            supports_tools: result
                .pointer("/capabilities/tools")
                .is_some_and(Value::is_object),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_result_type_is_complete_and_unknown_is_invalid() {
        assert_eq!(result_type(&json!({})).unwrap(), ResultType::Complete);
        assert_eq!(
            result_type(&json!({"resultType": "complete"})).unwrap(),
            ResultType::Complete
        );
        assert_eq!(
            result_type(&json!({"resultType": "input_required"})).unwrap(),
            ResultType::InputRequired
        );
        assert!(result_type(&json!({"resultType": "task"})).is_err());
        assert!(result_type(&json!({"resultType": 1})).is_err());
    }

    #[test]
    fn discovery_requires_a_version_list() {
        assert_eq!(Discovery::parse(&json!({})), None);
        assert_eq!(
            Discovery::parse(&json!({"protocolVersion": "2025-03-26", "capabilities": {}})),
            None
        );
        let found = Discovery::parse(&json!({
            "supportedVersions": ["2026-07-28", 3, "bad\nversion"],
            "capabilities": {"tools": {}},
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "srv"}}
        }))
        .unwrap();
        assert_eq!(found.supported, ["2026-07-28"]);
        assert_eq!(found.server_name.as_deref(), Some("srv"));
        assert!(found.supports_tools);
    }

    #[test]
    fn mutual_version_prefers_the_newest() {
        let offered = ["2025-03-26", "2025-11-25", "2025-06-18"].map(str::to_owned);
        assert_eq!(
            newest_mutual(legacy_versions(TransportBinding::Stdio), &offered),
            Some("2025-11-25")
        );
        assert_eq!(
            newest_mutual(legacy_versions(TransportBinding::StreamableHttp), &offered),
            Some("2025-06-18")
        );
        assert_eq!(newest_mutual(MODERN_PROTOCOL_VERSIONS, &offered), None);
    }

    #[test]
    fn request_meta_keeps_existing_entries() {
        let params = with_request_meta(
            Some(json!({"name": "t", "_meta": {"progressToken": 4}})),
            "2026-07-28",
        );
        assert_eq!(params["name"], json!("t"));
        assert_eq!(params["_meta"]["progressToken"], json!(4));
        assert_eq!(params["_meta"][META_CLIENT_CAPABILITIES], json!({}));
        assert_eq!(declared_version(Some(&params)), Some("2026-07-28"));
        assert_eq!(declared_version(Some(&json!({}))), None);
    }
}
