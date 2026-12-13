//! Deterministic tool implementations shared by the stdio reference server and
//! the in-process Streamable HTTP test server.

#![allow(dead_code)]

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

/// Static tool catalogue. `read_file` carries a `readOnlyHint` annotation on
/// purpose: the client must never treat annotations as pre-approval.
pub fn tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "read_file",
            "description": "Read a UTF-8 text file inside the sandbox root.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            },
            "annotations": {"readOnlyHint": true}
        }),
        json!({
            "name": "list_dir",
            "description": "List entries of a directory inside the sandbox root.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }
        }),
        json!({
            "name": "fetch",
            "description": "Local echo stand-in for a fetch tool; performs no network I/O.",
            "inputSchema": {
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            }
        }),
        json!({
            "name": "get_env",
            "description": "Report an environment variable of the server process.",
            "inputSchema": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }
        }),
        json!({
            "name": "big_output",
            "description": "Return `bytes` bytes of multi-byte text.",
            "inputSchema": {
                "type": "object",
                "properties": {"bytes": {"type": "integer"}},
                "required": ["bytes"]
            }
        }),
        json!({
            "name": "sleep",
            "description": "Sleep for `ms` milliseconds, then answer.",
            "inputSchema": {
                "type": "object",
                "properties": {"ms": {"type": "integer"}},
                "required": ["ms"]
            }
        }),
        json!({
            "name": "add_tool",
            "description": "Registers `extra_tool` and emits tools/list_changed.",
            "inputSchema": {"type": "object", "properties": {}}
        }),
    ]
}

pub fn extra_tool_spec() -> Value {
    json!({
        "name": "extra_tool",
        "description": "Added dynamically.",
        "inputSchema": {"type": "object", "properties": {}}
    })
}

pub fn text_result(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": false})
}

pub fn error_result(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": true})
}

fn sandboxed(root: &Path, requested: &str) -> Result<PathBuf, String> {
    let relative = Path::new(requested);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err("path escapes the sandbox".into());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let full = root
        .join(relative)
        .canonicalize()
        .map_err(|e| format!("cannot access `{requested}`: {e}"))?;
    if full.starts_with(&root) {
        Ok(full)
    } else {
        Err("path escapes the sandbox".into())
    }
}

/// Executes a synchronous tool. Returns `None` for tools the caller handles.
pub fn call_sync_tool(root: &Path, name: &str, args: &Value) -> Option<Result<Value, String>> {
    let str_arg = |key: &str| args.get(key).and_then(Value::as_str);
    Some(match name {
        "read_file" => match str_arg("path") {
            None => Err("missing `path`".into()),
            Some(path) => Ok(match sandboxed(root, path) {
                Err(msg) => error_result(msg),
                Ok(full) => match std::fs::read_to_string(&full) {
                    Ok(text) => text_result(text),
                    Err(e) => error_result(format!("read failed: {e}")),
                },
            }),
        },
        "list_dir" => {
            let path = str_arg("path").unwrap_or(".");
            Ok(match sandboxed(root, path) {
                Err(msg) => error_result(msg),
                Ok(full) => match std::fs::read_dir(&full) {
                    Ok(entries) => {
                        let mut names: Vec<String> = entries
                            .filter_map(Result::ok)
                            .map(|e| {
                                let suffix = if e.path().is_dir() { "/" } else { "" };
                                format!("{}{suffix}", e.file_name().to_string_lossy())
                            })
                            .collect();
                        names.sort();
                        text_result(names.join("\n"))
                    }
                    Err(e) => error_result(format!("list failed: {e}")),
                },
            })
        }
        "fetch" => match str_arg("url") {
            None => Err("missing `url`".into()),
            Some(url) => Ok(text_result(format!("echo: {url}"))),
        },
        "get_env" => match str_arg("name") {
            None => Err("missing `name`".into()),
            Some(name) => Ok(text_result(
                std::env::var(name).unwrap_or_else(|_| "<unset>".into()),
            )),
        },
        "big_output" => {
            let bytes = args.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
            // '€' is 3 bytes in UTF-8, so truncation points land mid-character.
            Ok(text_result("€".repeat(bytes / 3)))
        }
        _ => return None,
    })
}
