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
use crate::subscription::SubscribedLists;

/// Modern (handshake-free) revisions the client can speak, oldest first.
pub const MODERN_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28"];

/// Legacy revision requested in `initialize`, the newest one implemented.
pub const PROTOCOL_VERSION: &str = "2025-11-25";
/// Legacy revisions accepted from `initialize`, oldest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", PROTOCOL_VERSION];

/// Legacy revision to ask for when a server refuses [`PROTOCOL_VERSION`]
/// without listing what it supports. The specification names no version for
/// this case. This one introduced Streamable HTTP and is also what a server
/// assumes for clients that send no version header.
pub(crate) const FALLBACK_PROTOCOL_VERSION: &str = "2025-03-26";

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

/// Reads the versions a server lists in the `data` of an error.
pub(crate) fn listed_versions(data: Option<&Value>) -> Option<Vec<String>> {
    data?.get("supported").and_then(parse_versions)
}

/// Whether a list contains a revision Shale speaks, and so is a list of
/// protocol versions rather than of something else.
pub(crate) fn names_known_version(listed: &[String]) -> bool {
    newest_mutual(MODERN_PROTOCOL_VERSIONS, listed).is_some()
        || newest_mutual(SUPPORTED_PROTOCOL_VERSIONS, listed).is_some()
}

/// Whether the text of an error says that a protocol version is not supported.
///
/// The specification's example is `-32602` "Unsupported protocol version", but
/// servers differ in the code and in where they put the text. GitLab answers
/// "Invalid params" and explains it in `data`. An error that only mentions the
/// field, for example because it is missing, does not count.
pub(crate) fn refuses_version(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["protocol version", "protocolversion", "protocol_version"]
        .iter()
        .any(|name| text.contains(name))
        && [
            "support",
            "mismatch",
            "incompatible",
            "invalid protocol",
            "unknown protocol",
        ]
        .iter()
        .any(|refusal| text.contains(refusal))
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
pub(crate) fn with_request_meta(
    params: Option<Value>,
    version: &str,
    capabilities: &Value,
) -> Value {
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
    meta[META_CLIENT_CAPABILITIES] = capabilities.clone();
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
    pub supports_prompts: bool,
    pub supports_resources: bool,
    pub supports_completions: bool,
    /// The lists whose changes the server reports to subscribers.
    pub list_changed: SubscribedLists,
}

impl Discovery {
    /// Returns `None` if `result` is not a `DiscoverResult`. Some legacy
    /// servers answer unknown methods with an empty result, so success alone
    /// does not prove that a server is modern.
    pub fn parse(result: &Value) -> Option<Self> {
        if result_type(result).ok()? != ResultType::Complete {
            return None;
        }
        let supports = |capability: &str| {
            result
                .pointer(&format!("/capabilities/{capability}"))
                .is_some_and(Value::is_object)
        };
        let reports_changes = |capability: &str| {
            result.pointer(&format!("/capabilities/{capability}/listChanged"))
                == Some(&Value::Bool(true))
        };
        Some(Self {
            supported: parse_versions(result.get("supportedVersions")?)?,
            server_name: result
                .get("_meta")
                .and_then(|meta| meta.get(META_SERVER_INFO))
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            supports_tools: supports("tools"),
            supports_prompts: supports("prompts"),
            supports_resources: supports("resources"),
            supports_completions: supports("completions"),
            list_changed: SubscribedLists {
                tools: reports_changes("tools"),
                prompts: reports_changes("prompts"),
                resources: reports_changes("resources"),
            },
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
            "capabilities": {
                "tools": {"listChanged": true},
                "prompts": {"listChanged": true},
                "resources": {},
                "completions": {}
            },
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "srv"}}
        }))
        .unwrap();
        assert_eq!(found.supported, ["2026-07-28"]);
        assert_eq!(found.server_name.as_deref(), Some("srv"));
        assert!(found.supports_tools && found.supports_prompts);
        assert!(found.supports_resources && found.supports_completions);
        assert_eq!(
            found.list_changed,
            SubscribedLists {
                tools: true,
                prompts: true,
                resources: false,
            }
        );
    }

    #[test]
    fn only_errors_about_the_version_count_as_a_refusal() {
        for text in [
            "Unsupported protocol version",
            "Bad Request: Unsupported protocol version (supported versions: 2025-06-18)",
            r#"{"params":"Unsupported protocol version '2025-11-25'. Supported: 2025-06-18"}"#,
            "protocolVersion 2025-11-25 is not supported",
            "Protocol version mismatch",
        ] {
            assert!(refuses_version(text), "{text}");
        }
        for text in [
            "",
            "Invalid params",
            "Internal error",
            "Method not supported",
            "missing required field `protocolVersion`",
        ] {
            assert!(!refuses_version(text), "{text}");
        }
    }

    #[test]
    fn mutual_version_prefers_the_newest() {
        let offered = ["2025-03-26", "2025-11-25", "2025-06-18"].map(str::to_owned);
        assert_eq!(
            newest_mutual(SUPPORTED_PROTOCOL_VERSIONS, &offered),
            Some("2025-11-25")
        );
        assert_eq!(newest_mutual(MODERN_PROTOCOL_VERSIONS, &offered), None);
    }

    #[test]
    fn request_meta_keeps_existing_entries() {
        let params = with_request_meta(
            Some(json!({"name": "t", "_meta": {"progressToken": 4}})),
            "2026-07-28",
            &json!({"elicitation": {"form": {}}}),
        );
        assert_eq!(params["name"], json!("t"));
        assert_eq!(params["_meta"]["progressToken"], json!(4));
        assert_eq!(
            params["_meta"][META_CLIENT_CAPABILITIES],
            json!({"elicitation": {"form": {}}})
        );
        assert_eq!(declared_version(Some(&params)), Some("2026-07-28"));
        assert_eq!(declared_version(Some(&json!({}))), None);
    }
}
