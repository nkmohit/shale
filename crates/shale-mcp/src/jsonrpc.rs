//! JSON-RPC 2.0 message framing with explicit (non-`untagged`) dispatch.
//!
//! An incoming message is classified by which members are present:
//!
//! | members                         | kind                         |
//! | ------------------------------- | ---------------------------- |
//! | `method` + `id`                 | server → client request      |
//! | `method`, no `id`               | notification                 |
//! | `result` or `error` (+ `id`)    | response to a client request |

use serde_json::{Map, Number, Value, json};

use crate::error::{McpError, McpResult};
use crate::transport::MAX_MESSAGE_BYTES;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";

/// Maximum JSON container nesting depth accepted in JSON-RPC payloads.
pub const MAX_JSON_DEPTH: usize = 64;

/// Maximum number of messages accepted in a single JSON-RPC batch array.
pub const MAX_BATCH_SIZE: usize = 128;

/// Iteratively checks whether `value` exceeds `max_depth` levels of nested
/// arrays or objects without recursing on the call stack.
#[must_use]
pub fn exceeds_json_depth(value: &Value, max_depth: usize) -> bool {
    let mut stack: Vec<(&Value, usize)> = vec![(value, 0)];
    while let Some((node, depth)) = stack.pop() {
        if depth > max_depth {
            return true;
        }
        match node {
            Value::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            Value::Object(map) => {
                for val in map.values() {
                    stack.push((val, depth + 1));
                }
            }
            _ => {}
        }
    }
    false
}

/// Standard JSON-RPC error codes used by the client.
pub mod codes {
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// The server needs the user to visit a page first (MCP 2025-11-25).
    pub const URL_ELICITATION_REQUIRED: i64 = -32042;
}

/// A JSON-RPC request id, which may be a number or a string on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestId {
    Number(Number),
    Str(String),
}

impl RequestId {
    /// Returns the id as it must be echoed back on the wire.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Number(n) => Value::Number(n.clone()),
            Self::Str(s) => Value::String(s.clone()),
        }
    }

    /// Maps the id back to one of our monotonically increasing client ids.
    ///
    /// Servers occasionally echo integer ids as strings; both forms match.
    #[must_use]
    pub fn as_client_id(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.as_u64(),
            Self::Str(s) => s.parse().ok(),
        }
    }

    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Number(n) => Some(Self::Number(n.clone())),
            Value::String(s) => Some(Self::Str(s.clone())),
            _ => None,
        }
    }
}

/// The `error` member of a JSON-RPC response.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// A classified incoming JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// Response to one of our requests. `id` is `None` for error responses
    /// that carry a `null` id (e.g. parse errors).
    Response {
        id: Option<RequestId>,
        outcome: Result<Value, RpcErrorObject>,
    },
    /// Request initiated by the server; it MUST be answered.
    Request {
        id: RequestId,
        method: String,
        params: Option<Value>,
    },
    /// Fire-and-forget notification.
    Notification {
        method: String,
        params: Option<Value>,
    },
}

fn protocol(msg: impl Into<String>) -> McpError {
    McpError::Protocol(msg.into())
}

/// Classifies one decoded JSON value as a JSON-RPC message.
pub fn classify(value: Value) -> McpResult<Incoming> {
    if exceeds_json_depth(&value, MAX_JSON_DEPTH) {
        return Err(protocol(format!(
            "json-rpc message exceeds maximum nesting depth of {MAX_JSON_DEPTH}"
        )));
    }
    let Value::Object(mut obj) = value else {
        return Err(protocol("json-rpc message is not an object"));
    };
    match obj.get("jsonrpc") {
        Some(Value::String(v)) if v == JSONRPC_VERSION => {}
        _ => return Err(protocol("missing or unsupported `jsonrpc` version")),
    }

    if let Some(method) = obj.remove("method") {
        if obj.contains_key("result") || obj.contains_key("error") {
            return Err(protocol(
                "json-rpc message must not combine `method` with `result` or `error`",
            ));
        }
        let Value::String(method) = method else {
            return Err(protocol("`method` must be a string"));
        };
        let params = obj.remove("params").filter(|p| !p.is_null());
        return match obj.remove("id") {
            None => Ok(Incoming::Notification { method, params }),
            Some(raw) => {
                let id = RequestId::from_value(&raw)
                    .ok_or_else(|| protocol("request `id` must be a string or number"))?;
                Ok(Incoming::Request { id, method, params })
            }
        };
    }

    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    if has_result == has_error {
        return Err(protocol(
            "message has no `method` and not exactly one of `result`/`error`",
        ));
    }
    let id = match obj.remove("id") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            RequestId::from_value(&raw)
                .ok_or_else(|| protocol("response `id` must be a string or number"))?,
        ),
    };
    if has_error {
        let error = obj.remove("error").unwrap_or(Value::Null);
        let Value::Object(error) = error else {
            return Err(protocol("`error` must be an object"));
        };
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .ok_or_else(|| protocol("`error.code` must be an integer"))?;
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol("`error.message` must be a string"))?
            .to_owned();
        let data = error.get("data").cloned();
        Ok(Incoming::Response {
            id,
            outcome: Err(RpcErrorObject {
                code,
                message,
                data,
            }),
        })
    } else {
        if id.is_none() {
            return Err(protocol("result response is missing an `id`"));
        }
        let result = obj.remove("result").unwrap_or(Value::Null);
        Ok(Incoming::Response {
            id,
            outcome: Ok(result),
        })
    }
}

/// Parses a payload that is either one message or a batch (array) of messages.
pub fn parse_payload(bytes: &[u8]) -> McpResult<Vec<Incoming>> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES));
    }
    let value: Value = serde_json::from_slice(bytes)?;
    if exceeds_json_depth(&value, MAX_JSON_DEPTH) {
        return Err(protocol(format!(
            "json-rpc payload exceeds maximum nesting depth of {MAX_JSON_DEPTH}"
        )));
    }
    match value {
        Value::Array(items) => {
            if items.is_empty() {
                return Err(protocol("empty json-rpc batch"));
            }
            if items.len() > MAX_BATCH_SIZE {
                return Err(protocol(format!(
                    "json-rpc batch exceeds maximum size of {MAX_BATCH_SIZE}"
                )));
            }
            items.into_iter().map(classify).collect()
        }
        other => Ok(vec![classify(other)?]),
    }
}

/// Builds a request object.
#[must_use]
pub fn request(id: u64, method: &str, params: Option<Value>) -> Value {
    let mut obj = Map::new();
    obj.insert("jsonrpc".into(), json!(JSONRPC_VERSION));
    obj.insert("id".into(), json!(id));
    obj.insert("method".into(), json!(method));
    if let Some(params) = params {
        obj.insert("params".into(), params);
    }
    Value::Object(obj)
}

/// Builds a notification object (no `id`).
#[must_use]
pub fn notification(method: &str, params: Option<Value>) -> Value {
    let mut obj = Map::new();
    obj.insert("jsonrpc".into(), json!(JSONRPC_VERSION));
    obj.insert("method".into(), json!(method));
    if let Some(params) = params {
        obj.insert("params".into(), params);
    }
    Value::Object(obj)
}

/// Builds a successful reply to a server → client request.
#[must_use]
pub fn result_reply(id: &RequestId, result: Value) -> Value {
    json!({"jsonrpc": JSONRPC_VERSION, "id": id.to_value(), "result": result})
}

/// Builds an error reply to a server → client request.
#[must_use]
pub fn error_reply(id: &RequestId, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id.to_value(),
        "error": {"code": code, "message": message},
    })
}

/// Builds the reply a transport sends by itself for a server → client request.
///
/// `elicitation/create` goes to the client instead when it can ask the user.
/// Of the rest only `ping` succeeds; every other method is answered with
/// `-32601 Method not found` (silence would leave the server waiting forever).
/// Only legacy servers may send requests; modern clients must not write
/// responses at all.
#[must_use]
pub fn reply_to_server_request(id: &RequestId, method: &str) -> Value {
    if method == "ping" {
        result_reply(id, json!({}))
    } else {
        error_reply(id, codes::METHOD_NOT_FOUND, "Method not found")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> McpResult<Incoming> {
        classify(serde_json::from_str(text).unwrap())
    }

    #[test]
    fn classifies_response_request_notification() {
        match parse(r#"{"jsonrpc":"2.0","id":7,"result":{"a":1}}"#).unwrap() {
            Incoming::Response { id, outcome } => {
                assert_eq!(id.unwrap().as_client_id(), Some(7));
                assert_eq!(outcome.unwrap(), json!({"a": 1}));
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse(r#"{"jsonrpc":"2.0","id":"s-1","method":"ping"}"#).unwrap() {
            Incoming::Request { id, method, params } => {
                assert_eq!(id, RequestId::Str("s-1".into()));
                assert_eq!(method, "ping");
                assert!(params.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse(r#"{"jsonrpc":"2.0","method":"notifications/x","params":{"k":1}}"#).unwrap() {
            Incoming::Notification { method, params } => {
                assert_eq!(method, "notifications/x");
                assert_eq!(params, Some(json!({"k": 1})));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn string_echoed_ids_map_to_client_ids() {
        match parse(r#"{"jsonrpc":"2.0","id":"42","result":{}}"#).unwrap() {
            Incoming::Response { id, .. } => assert_eq!(id.unwrap().as_client_id(), Some(42)),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(RequestId::Str("abc".into()).as_client_id(), None);
    }

    #[test]
    fn error_responses_keep_code_and_message() {
        match parse(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad","data":3}}"#)
            .unwrap()
        {
            Incoming::Response { outcome, .. } => {
                let err = outcome.unwrap_err();
                assert_eq!(err.code, -32602);
                assert_eq!(err.message, "bad");
                assert_eq!(err.data, Some(json!(3)));
            }
            other => panic!("unexpected {other:?}"),
        }
        // `null` id error responses are accepted.
        assert!(matches!(
            parse(r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse"}}"#)
                .unwrap(),
            Incoming::Response { id: None, .. }
        ));
    }

    #[test]
    fn rejects_malformed_messages() {
        assert!(parse(r#"{"id":1,"result":{}}"#).is_err());
        assert!(parse(r#"{"jsonrpc":"1.0","id":1,"result":{}}"#).is_err());
        assert!(parse(r#"{"jsonrpc":"2.0","id":1}"#).is_err());
        assert!(parse(r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{}}"#).is_err());
        assert!(parse(r#"{"jsonrpc":"2.0","id":null,"result":{}}"#).is_err());
        assert!(parse(r#"{"jsonrpc":"2.0","id":null,"method":"x"}"#).is_err());
        assert!(parse(r#"{"jsonrpc":"2.0","method":5}"#).is_err());
        assert!(parse("[1]").is_err());
    }

    #[test]
    fn parses_batches() {
        let msgs = parse_payload(
            br#"[{"jsonrpc":"2.0","method":"a"},{"jsonrpc":"2.0","id":1,"result":{}}]"#,
        )
        .unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(parse_payload(b"[]").is_err());
        assert!(parse_payload(b"not json").is_err());
    }

    #[test]
    fn ping_gets_empty_result_and_unknown_methods_get_32601() {
        let id = RequestId::Str("p".into());
        assert_eq!(
            reply_to_server_request(&id, "ping"),
            json!({"jsonrpc":"2.0","id":"p","result":{}})
        );
        let reply = reply_to_server_request(&RequestId::Number(5.into()), "sampling/createMessage");
        assert_eq!(reply["id"], json!(5));
        assert_eq!(reply["error"]["code"], json!(-32601));
    }

    #[test]
    fn builders_omit_absent_params() {
        let n = notification("notifications/initialized", None);
        assert!(n.get("params").is_none() && n.get("id").is_none());
        let r = request(3, "tools/list", Some(json!({})));
        assert_eq!(r["id"], json!(3));
        assert_eq!(r["params"], json!({}));
    }
}
