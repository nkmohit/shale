//! Secret classification, URL/SSRF validation, JSONC sanitization, and shared MCP entry parsing.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde_json::{Map, Value};
use shale_core::provider::SecretKey;
use url::Url;

use crate::error::{ProviderError, redact};

use super::{ExternalAppKind, ImportedMcpServer, ImportedMcpTransport, MAX_CONFIG_IMPORT_BYTES};

// ---------------------------------------------------------------------------
// Secret Classification & URL Validation Helpers
// ---------------------------------------------------------------------------

/// Returns `true` if `key` looks like an environment variable holding sensitive
/// credentials (API keys, tokens, passwords, connection strings, private keys).
#[must_use]
pub fn is_secret_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    // Common non-secret system/runtime variables that must not false-positive.
    if matches!(
        upper.as_str(),
        "PWD"
            | "OLDPWD"
            | "HOME"
            | "PATH"
            | "NODE_ENV"
            | "RUST_LOG"
            | "LOG_LEVEL"
            | "DEBUG"
            | "PORT"
            | "HOST"
            | "TZ"
            | "LANG"
            | "LC_ALL"
            | "TERM"
            | "SHELL"
            | "USER"
            | "USERNAME"
            | "EDITOR"
            | "VISUAL"
            | "WORKSPACE"
            | "PROJECT_ROOT"
    ) {
        return false;
    }
    if matches!(upper.as_str(), "KEY" | "PASS" | "PAT" | "DSN" | "JWT") {
        return true;
    }
    const SECRET_TOKENS: &[&str] = &[
        "API_KEY",
        "APIKEY",
        "_KEY",
        "KEY_",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "_PASS",
        "PASS_",
        "AUTH",
        "CREDENTIAL",
        "PRIVATE",
        "BEARER",
        "COOKIE",
        "SIGNING",
        "ACCESS_KEY",
        "DATABASE_URL",
        "CONNECTION_STRING",
        "WEBHOOK",
        "OAUTH",
        "SESSION",
        "_PAT",
        "PAT_",
        "_DSN",
        "DSN_",
        "_JWT",
        "JWT_",
        "_PEM",
    ];
    SECRET_TOKENS.iter().any(|needle| upper.contains(needle))
}

/// Returns `true` if `value` resembles a raw credential/token even when stored
/// under an unremarkable variable or header name.
#[must_use]
pub fn looks_like_secret_value(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_live_",
        "sk_test_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "AIza",
        "hf_",
        "gsk_",
        "pplx-",
        "AKIA",
        "ASIA",
        "npm_",
        "glpat-",
        "Bearer ",
        "bearer ",
        "Basic ",
        "basic ",
    ];
    if PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return true;
    }
    // JWT shape: eyJ... . ... . ...
    if trimmed.starts_with("eyJ") && trimmed.matches('.').count() == 2 && trimmed.len() >= 24 {
        return true;
    }
    // Embedded credentials in a connection URL (`scheme://user:pass@host`).
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if authority.contains('@') && authority.contains(':') {
            return true;
        }
    }
    false
}

/// Returns `true` if an HTTP header name typically carries sensitive auth material.
#[must_use]
pub fn is_secret_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    ) {
        return true;
    }
    const SECRET_PARTS: &[&str] = &[
        "key",
        "token",
        "secret",
        "auth",
        "password",
        "credential",
        "signature",
    ];
    SECRET_PARTS.iter().any(|p| lower.contains(p))
}

pub(super) fn is_placeholder_reference(value: &str) -> bool {
    let trimmed = value.trim();
    (trimmed.starts_with("${") && trimmed.ends_with('}'))
        || (trimmed.starts_with("$env:") && trimmed.len() > 5)
}

pub(super) fn slugify(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "unnamed".to_owned()
    } else {
        out
    }
}

pub(super) fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_blocked_mcp_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_mcp_ip(IpAddr::V4(v4));
            }
            v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80 || v6.is_multicast()
        }
    }
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Validates an imported MCP HTTP/SSE URL against scheme, credential, and SSRF rules.
pub(super) fn validate_mcp_url(server_name: &str, raw: &str) -> Result<String, ProviderError> {
    if has_control_chars(raw) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not contain control characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not be empty"
        )));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ProviderError::InvalidConfig(format!("MCP server `{server_name}`: invalid URL"))
    })?;
    match parsed.scheme() {
        "https" | "http" => {}
        other => {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: unsupported URL scheme `{other}` (use https or loopback http)"
            )));
        }
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || trimmed
            .split_once("://")
            .map(|(_, r)| r.split(['/', '?', '#']).next().unwrap_or(r))
            .is_some_and(|auth| auth.contains('@'))
    {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not embed credentials; use headers stored in the OS keychain"
        )));
    }
    if parsed.fragment().is_some() {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL must not contain a fragment"
        )));
    }
    if let Some(query) = parsed.query() {
        let lower_q = query.to_ascii_lowercase();
        for forbidden in ["key=", "api_key=", "apikey=", "token=", "secret=", "auth="] {
            if lower_q.contains(forbidden) {
                return Err(ProviderError::InvalidConfig(format!(
                    "MCP server `{server_name}`: URL query string must not carry credentials"
                )));
            }
        }
    }
    let blocked = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => is_blocked_mcp_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_blocked_mcp_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => {
            let norm = d.trim_end_matches('.').to_ascii_lowercase();
            matches!(
                norm.as_str(),
                "metadata.google.internal"
                    | "metadata.goog"
                    | "metadata.aws.internal"
                    | "instance-data"
                    | "169.254.169.254"
            )
        }
        None => true,
    };
    if blocked {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: URL targets a blocked link-local, unspecified, or metadata address"
        )));
    }
    if parsed.scheme() == "http" && !is_loopback_url(&parsed) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: plain http:// is only allowed for loopback MCP servers; use https://"
        )));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// JSONC Sanitizer (comments & trailing commas outside string literals)
// ---------------------------------------------------------------------------

/// Strips UTF-8 BOM, `//` line comments, `/* ... */` block comments, and
/// trailing commas outside JSON string literals so real-world VS Code, Cursor,
/// and Zed `settings.json` files parse cleanly.
fn strip_jsonc(input: &str) -> String {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
    let no_comments = strip_jsonc_comments(trimmed);
    strip_trailing_commas(&no_comments)
}

fn strip_jsonc_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if next == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    if bytes[i] == b'\n' {
                        out.push(b'\n');
                    }
                    i += 1;
                }
                if i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i = bytes.len();
                }
                continue;
            }
        }
        out.push(b);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b',' {
            let mut look = i + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && matches!(bytes[look], b'}' | b']') {
                i += 1;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

pub(super) fn parse_config_root(
    label: &str,
    raw: &str,
    allow_jsonc: bool,
) -> Result<Map<String, Value>, ProviderError> {
    if raw.len() > MAX_CONFIG_IMPORT_BYTES {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: config exceeds maximum allowed size of {MAX_CONFIG_IMPORT_BYTES} bytes"
        )));
    }
    let normalized = if allow_jsonc {
        strip_jsonc(raw)
    } else {
        raw.strip_prefix('\u{feff}').unwrap_or(raw).to_owned()
    };
    let parsed: Value = serde_json::from_str(&normalized).map_err(|e| {
        ProviderError::InvalidConfig(format!(
            "{label}: invalid JSON ({})",
            redact(&e.to_string(), None)
        ))
    })?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(ProviderError::InvalidConfig(format!(
            "{label}: root JSON value must be an object"
        ))),
    }
}

pub(super) fn parse_string_vec(
    server_name: &str,
    field: &str,
    value: Option<&Value>,
) -> Result<Vec<String>, ProviderError> {
    let Some(val) = value else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: `{field}` must be an array of strings"
        )));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: every element in `{field}` must be a string"
            )));
        };
        if has_control_chars(s) {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: `{field}` entries must not contain control characters"
            )));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

type PartitionedMap = (BTreeMap<String, String>, BTreeMap<String, SecretKey>);

pub(super) fn partition_env_map(
    server_name: &str,
    value: Option<&Value>,
    warnings: &mut Vec<String>,
) -> Result<PartitionedMap, ProviderError> {
    let mut plain = BTreeMap::new();
    let mut secrets = BTreeMap::new();
    let Some(val) = value else {
        return Ok((plain, secrets));
    };
    let Some(obj) = val.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: `env` must be a JSON object"
        )));
    };
    for (k, v) in obj {
        let key = k.trim();
        if key.is_empty() || has_control_chars(key) {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: invalid environment variable name"
            )));
        }
        let val_str = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => {
                return Err(ProviderError::InvalidConfig(format!(
                    "MCP server `{server_name}`: env var `{key}` must be a string, number, or boolean"
                )));
            }
        };
        if is_placeholder_reference(&val_str) {
            warnings.push(format!(
                "env var `{key}` uses an IDE placeholder reference; configure its value in Shale settings"
            ));
        }
        if is_secret_env_key(key) || looks_like_secret_value(&val_str) {
            secrets.insert(key.to_owned(), SecretKey::new(val_str));
        } else {
            plain.insert(key.to_owned(), val_str);
        }
    }
    Ok((plain, secrets))
}

pub(super) fn partition_headers_map(
    server_name: &str,
    value: Option<&Value>,
    warnings: &mut Vec<String>,
) -> Result<PartitionedMap, ProviderError> {
    let mut plain = BTreeMap::new();
    let mut secrets = BTreeMap::new();
    let Some(val) = value else {
        return Ok((plain, secrets));
    };
    let Some(obj) = val.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: `headers` must be a JSON object"
        )));
    };
    for (k, v) in obj {
        let name = k.trim();
        if name.is_empty() || has_control_chars(name) {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: invalid HTTP header name"
            )));
        }
        let Some(val_str) = v.as_str() else {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: HTTP header `{name}` value must be a string"
            )));
        };
        if has_control_chars(val_str) {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{server_name}`: HTTP header `{name}` must not contain control characters"
            )));
        }
        if is_placeholder_reference(val_str) {
            warnings.push(format!(
                "header `{name}` uses an IDE placeholder reference; configure its secret in Shale keychain"
            ));
        }
        if is_secret_header_name(name) || looks_like_secret_value(val_str) {
            secrets.insert(name.to_owned(), SecretKey::new(val_str));
        } else {
            plain.insert(name.to_owned(), val_str.to_owned());
        }
    }
    Ok((plain, secrets))
}

pub(super) fn entry_enabled(obj: &Map<String, Value>) -> bool {
    if obj
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    obj.get("enabled").and_then(Value::as_bool).unwrap_or(true)
}

pub(super) fn parse_mcp_entry(
    source: ExternalAppKind,
    name: &str,
    entry: &Value,
    allow_http: bool,
) -> Result<ImportedMcpServer, ProviderError> {
    let Some(obj) = entry.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{name}`: configuration must be a JSON object"
        )));
    };
    let mut warnings = Vec::new();
    let enabled = entry_enabled(obj);

    let explicit_type = obj
        .get("type")
        .or_else(|| obj.get("transport"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());

    let url_field = obj
        .get("url")
        .or_else(|| obj.get("serverUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let is_http = match explicit_type.as_deref() {
        Some("http" | "sse" | "streamable_http" | "streamable-http") => true,
        Some("stdio") => false,
        Some(other) => {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{name}`: unsupported transport type `{other}`"
            )));
        }
        None => url_field.is_some() && !obj.contains_key("command"),
    };

    if is_http {
        if !allow_http {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{name}`: HTTP/SSE transport is not supported by {} stdio format",
                source.display_name()
            )));
        }
        let Some(raw_url) = url_field else {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{name}`: HTTP/SSE server requires a non-empty `url`"
            )));
        };
        let url = validate_mcp_url(name, raw_url)?;
        let (headers, secret_headers) =
            partition_headers_map(name, obj.get("headers"), &mut warnings)?;
        let (_, secret_env_vars) = partition_env_map(name, obj.get("env"), &mut warnings)?;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source,
            transport: ImportedMcpTransport::Http {
                url,
                headers,
                protocol_hint: explicit_type,
            },
            enabled,
            secret_env_vars,
            secret_headers,
            warnings,
        });
    }

    // Stdio transport
    let command = match obj.get("command").and_then(Value::as_str) {
        Some(cmd) if !cmd.trim().is_empty() => {
            if has_control_chars(cmd) {
                return Err(ProviderError::InvalidConfig(format!(
                    "MCP server `{name}`: `command` must not contain control characters"
                )));
            }
            cmd.trim().to_owned()
        }
        _ => {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{name}`: stdio server requires a non-empty `command` string"
            )));
        }
    };
    let args = parse_string_vec(name, "args", obj.get("args"))?;
    let (env, secret_env_vars) = partition_env_map(name, obj.get("env"), &mut warnings)?;

    Ok(ImportedMcpServer {
        id: slugify(name),
        name: name.to_owned(),
        source,
        transport: ImportedMcpTransport::Stdio { command, args, env },
        enabled,
        secret_env_vars,
        secret_headers: BTreeMap::new(),
        warnings,
    })
}
