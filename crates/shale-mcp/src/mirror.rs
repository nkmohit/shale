//! HTTP headers that mirror parts of a modern JSON-RPC request body.
//!
//! From `2026-07-28`, Streamable HTTP clients repeat the method, the name of the
//! tool or prompt or the URI of the resource,
//! and any tool parameter annotated with `x-mcp-header` as headers, so that
//! proxies can route a request without parsing it. Servers reject a request
//! whose headers and body disagree.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

const METHOD_HEADER: &str = "mcp-method";
const NAME_HEADER: &str = "mcp-name";
const PARAM_HEADER_PREFIX: &str = "mcp-param-";
const ANNOTATION: &str = "x-mcp-header";
/// Largest integer magnitude a mirrored parameter may have (2^53 - 1).
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// One tool parameter that must be repeated as an `Mcp-Param-*` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolHeaderBinding {
    header: HeaderName,
    /// `properties` keys leading from the schema root to the parameter.
    path: Vec<String>,
}

/// Header bindings of every tool that declares any, keyed by tool name.
pub type ToolHeaderBindings = HashMap<String, Vec<ToolHeaderBinding>>;

/// Whether `name` is derived from the request body and so cannot be configured.
pub(crate) fn is_mirrored_header(name: &str) -> bool {
    name == METHOD_HEADER || name == NAME_HEADER || name.starts_with(PARAM_HEADER_PREFIX)
}

/// Collects the `x-mcp-header` annotations of a tool's `inputSchema`.
///
/// # Errors
/// Returns the reason if any annotation breaks the specification's rules. The
/// client must then exclude the tool.
pub(crate) fn tool_header_bindings(schema: &Value) -> Result<Vec<ToolHeaderBinding>, String> {
    let mut bindings = Vec::new();
    collect(schema, Some(&[]), &mut bindings)?;
    let mut seen = HashSet::new();
    for binding in &bindings {
        // `HeaderName` is already lowercase, so this ignores case.
        if !seen.insert(&binding.header) {
            return Err(format!("duplicate `{ANNOTATION}` for `{}`", binding.header));
        }
    }
    Ok(bindings)
}

/// Visits one schema node. `path` is `None` once the node can no longer be
/// reached from the root through `properties` alone. Recursion is bounded
/// because callers reject schemas deeper than `MAX_JSON_DEPTH` first.
fn collect(
    schema: &Value,
    path: Option<&[String]>,
    out: &mut Vec<ToolHeaderBinding>,
) -> Result<(), String> {
    let Value::Object(schema) = schema else {
        return Ok(());
    };
    if let Some(annotation) = schema.get(ANNOTATION) {
        let path = path.filter(|p| !p.is_empty()).ok_or_else(|| {
            format!("`{ANNOTATION}` is only allowed on properties reachable from the schema root")
        })?;
        if !is_mirrorable_type(schema.get("type")) {
            return Err(format!(
                "`{ANNOTATION}` requires a string, integer or boolean parameter"
            ));
        }
        let header = annotation
            .as_str()
            .filter(|name| !name.is_empty())
            .and_then(|name| {
                HeaderName::from_bytes(format!("{PARAM_HEADER_PREFIX}{name}").as_bytes()).ok()
            })
            .ok_or_else(|| format!("`{ANNOTATION}` is not a valid header name"))?;
        out.push(ToolHeaderBinding {
            header,
            path: path.to_vec(),
        });
    }
    for (keyword, value) in schema {
        match keyword.as_str() {
            "properties" => {
                let Value::Object(properties) = value else {
                    continue;
                };
                for (name, property) in properties {
                    let child = path.map(|p| {
                        let mut child = p.to_vec();
                        child.push(name.clone());
                        child
                    });
                    collect(property, child.as_deref(), out)?;
                }
            }
            // Maps whose keys are names, not schema keywords.
            "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => {
                if let Value::Object(schemas) = value {
                    for schema in schemas.values() {
                        collect(schema, None, out)?;
                    }
                }
            }
            // Plain data that may contain an identically named key.
            "default" | "const" | "enum" | "examples" => {}
            _ => match value {
                Value::Array(items) => {
                    for item in items {
                        collect(item, None, out)?;
                    }
                }
                other => collect(other, None, out)?,
            },
        }
    }
    Ok(())
}

/// Accepts one permitted primitive type, optionally combined with `null`.
fn is_mirrorable_type(declared: Option<&Value>) -> bool {
    let permitted = |v: &Value| matches!(v.as_str(), Some("string" | "integer" | "boolean"));
    match declared {
        Some(Value::Array(types)) => {
            let mut concrete = types.iter().filter(|t| t.as_str() != Some("null"));
            concrete.next().is_some_and(permitted) && concrete.next().is_none()
        }
        Some(single) => permitted(single),
        None => false,
    }
}

/// Builds the headers for a modern request.
pub(crate) fn mirrored_headers(
    method: &str,
    params: Option<&Value>,
    bindings: &ToolHeaderBindings,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(method) {
        headers.insert(HeaderName::from_static(METHOD_HEADER), value);
    }
    let named_by = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return headers,
    };
    let Some(name) = params.and_then(|p| p.get(named_by)).and_then(Value::as_str) else {
        return headers;
    };
    if let Some(value) = encode(name) {
        headers.insert(HeaderName::from_static(NAME_HEADER), value);
    }
    if method != "tools/call" {
        return headers;
    }
    let arguments = params.and_then(|p| p.get("arguments"));
    for binding in bindings.get(name).into_iter().flatten() {
        let argument = binding
            .path
            .iter()
            .try_fold(arguments, |node, key| Some(node?.get(key)))
            .flatten();
        // An argument that does not match its schema gets no header. The
        // server reports the mismatch, as it would for any invalid argument.
        if let Some(mut value) = argument.and_then(header_text).as_deref().and_then(encode) {
            value.set_sensitive(true);
            headers.insert(binding.header.clone(), value);
        }
    }
    headers
}

/// Text form of a primitive argument; `None` for `null` and everything else
/// that must not be mirrored.
fn header_text(argument: &Value) -> Option<String> {
    match argument {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        // JSON Schema also counts numbers such as `42.0` as integers.
        Value::Number(number) => number
            .as_i64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|n| n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER as f64)
                    .map(|n| n as i64)
            })
            .filter(|n| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(n))
            .map(|n| n.to_string()),
        _ => None,
    }
}

/// Encodes `text` as a header value, using the specification's Base64 form
/// when the plain text would be unsafe or ambiguous.
fn encode(text: &str) -> Option<HeaderValue> {
    let printable = text
        .bytes()
        .all(|b| b == b'\t' || (b' '..=b'~').contains(&b));
    let padded = text.starts_with([' ', '\t']) || text.ends_with([' ', '\t']);
    let looks_encoded = text.starts_with("=?base64?") && text.ends_with("?=");
    if printable && !padded && !looks_encoded {
        HeaderValue::from_str(text).ok()
    } else {
        HeaderValue::from_str(&format!("=?base64?{}?=", BASE64.encode(text))).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encodes_the_examples_from_the_specification() {
        for (text, expected) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encode(text).unwrap(), expected, "{text:?}");
        }
    }

    #[test]
    fn mirrors_annotated_parameters_and_omits_absent_ones() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": {"type": "string", "x-mcp-header": "Region"},
                "dry_run": {"type": "boolean", "x-mcp-header": "Dry-Run"},
                "note": {"type": ["string", "null"], "x-mcp-header": "Note"},
                "missing": {"type": "string", "x-mcp-header": "Missing"},
                "options": {
                    "type": "object",
                    "properties": {"limit": {"type": "integer", "x-mcp-header": "Limit"}}
                },
                // A parameter that happens to share the annotation's name.
                "x-mcp-header": {"type": "string"}
            }
        });
        let bindings =
            HashMap::from([("query".to_owned(), tool_header_bindings(&schema).unwrap())]);
        let params = json!({
            "name": "query",
            "arguments": {
                "region": "us-west1", "dry_run": false, "note": null,
                "options": {"limit": -7}
            }
        });
        let headers = mirrored_headers("tools/call", Some(&params), &bindings);
        assert_eq!(headers["mcp-method"], "tools/call");
        assert_eq!(headers["mcp-name"], "query");
        assert_eq!(headers["mcp-param-region"], "us-west1");
        assert_eq!(headers["mcp-param-dry-run"], "false");
        assert_eq!(headers["mcp-param-limit"], "-7");
        assert_eq!(headers.len(), 5, "{headers:?}");

        let headers = mirrored_headers("tools/list", Some(&json!({})), &bindings);
        assert_eq!(headers.len(), 1);
    }

    #[test]
    fn integral_floats_are_mirrored_as_integers() {
        for (argument, expected) in [
            (json!(42), Some("42")),
            (json!(42.0), Some("42")),
            (json!(-7.0), Some("-7")),
            (json!(-0.0), Some("0")),
            (json!(1e3), Some("1000")),
            (json!(9_007_199_254_740_991.0), Some("9007199254740991")),
            (json!(9_007_199_254_740_992.0), None),
            (json!(u64::MAX), None),
            (json!(1e300), None),
            (json!(42.5), None),
        ] {
            assert_eq!(header_text(&argument).as_deref(), expected, "{argument}");
        }
    }

    #[test]
    fn rejects_annotations_that_break_the_rules() {
        let property = |schema: Value| json!({"type": "object", "properties": {"p": schema}});
        for schema in [
            property(json!({"type": "string", "x-mcp-header": ""})),
            property(json!({"type": "string", "x-mcp-header": "bad name"})),
            property(json!({"type": "string", "x-mcp-header": "a\r\nb"})),
            property(json!({"type": "string", "x-mcp-header": 5})),
            property(json!({"type": "number", "x-mcp-header": "N"})),
            property(json!({"type": "object", "x-mcp-header": "O"})),
            property(json!({"x-mcp-header": "Untyped"})),
            property(json!({"type": "array", "items": {"type": "string", "x-mcp-header": "I"}})),
            property(json!({"anyOf": [{"type": "string", "x-mcp-header": "A"}]})),
            json!({"type": "string", "x-mcp-header": "Root"}),
            json!({"$defs": {"d": {"type": "string", "x-mcp-header": "D"}}}),
            json!({"properties": {
                "a": {"type": "string", "x-mcp-header": "Same"},
                "b": {"type": "string", "x-mcp-header": "same"}
            }}),
        ] {
            assert!(tool_header_bindings(&schema).is_err(), "{schema}");
        }
    }

    #[test]
    fn prompts_and_resources_are_named_too() {
        for (method, params) in [
            ("prompts/get", json!({"name": "review"})),
            ("resources/read", json!({"uri": "review"})),
        ] {
            let headers = mirrored_headers(method, Some(&params), &ToolHeaderBindings::new());
            assert_eq!(headers[METHOD_HEADER], method);
            assert_eq!(headers[NAME_HEADER], "review");
        }
        let list = mirrored_headers("prompts/list", Some(&json!({})), &ToolHeaderBindings::new());
        assert!(!list.contains_key(NAME_HEADER));
    }
}
