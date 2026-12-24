//! Reads MCP server entries, whichever app wrote them.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use shale_core::events::ExternalAppKind;
use shale_core::jsonc::strip_jsonc;
use shale_net::has_control_chars;

use crate::error::{ProviderError, redact};
use crate::yaml_config::parse_yaml_mapping;

use super::endpoints::validate_mcp_url;
use super::security::{
    braced_references, contains_placeholder, is_env_reference, partition_args, partition_env_map,
    partition_headers_map, partition_url, quoted_list,
};
use super::{ImportedMcpServer, ImportedMcpTransport, MAX_CONFIG_IMPORT_BYTES};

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
        strip_jsonc(raw).map_err(|err| {
            ProviderError::InvalidConfig(format!("{label}: invalid JSONC ({err})"))
        })?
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

/// Parses a configuration file that may be JSON, JSONC or YAML.
///
/// The format is chosen from the content, because the caller may not know the file name.
pub(super) fn parse_json_or_yaml_root(
    label: &str,
    raw: &str,
) -> Result<Map<String, Value>, ProviderError> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim_start();
    // JSONC files may open with a `//` or `/*` comment; YAML comments use `#`.
    if text.starts_with(['{', '[']) || text.starts_with("//") || text.starts_with("/*") {
        parse_config_root(label, raw, true)
    } else {
        parse_yaml_mapping(label, raw)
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

pub(super) fn explicit_transport_type(obj: &Map<String, Value>) -> Option<String> {
    obj.get("type")
        .or_else(|| obj.get("transport"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
}

/// Warns about source fields that change how a server runs but have no Shale equivalent.
pub(super) fn warn_unsupported_fields(obj: &Map<String, Value>, warnings: &mut Vec<String>) {
    let is_set = |field: &str| {
        obj.get(field)
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
    };
    if is_set("envFile") {
        warnings.push(
            "`envFile` is not supported and was not read; add its variables in Shale settings"
                .to_owned(),
        );
    }
    if is_set("cwd") {
        warnings.push(
            "`cwd` is not supported; relative paths will not resolve against that directory"
                .to_owned(),
        );
    }
}

/// Returns `false`, with a warning, when the source declares the 2024-11-05 HTTP+SSE
/// transport. `shale-mcp` speaks only Streamable HTTP, so connecting would always fail.
pub(super) fn remote_transport_is_supported(
    transport_type: Option<&str>,
    warnings: &mut Vec<String>,
) -> bool {
    if transport_type != Some("sse") {
        return true;
    }
    warnings.push(
        "legacy SSE transport not supported; imported disabled, switch to the server's Streamable HTTP URL to use it"
            .to_owned(),
    );
    false
}

/// Names a reference for a warning. Only the leading variable name is shown, because the
/// rest of a shell form such as `${TOKEN:-default}` can be a secret.
fn reference_label(reference: &str) -> String {
    let name: String = reference
        .trim_start()
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .collect();
    if name.len() == reference.len() {
        format!("${{{name}}}")
    } else {
        format!("${{{name}\u{2026}}}")
    }
}

/// Returns `false`, with a warning, when `command` or `args` contain a reference that Shale
/// does not expand. Unlike an env var these cannot be left unset, and launching with the
/// literal text would run the server against the wrong path or argument.
///
/// In `args`, `${NAME}` is accepted when the entry's own `env` defines `NAME`: the server or
/// its shell expands it from the environment (`mcp-remote` documents this for headers), and
/// that keeps the secret out of `args`. This also holds when the variable was left unset
/// during import, because it works again once its value is set in Shale. Nothing expands
/// `command`, so any reference there is unresolved.
pub(super) fn launch_command_is_resolved(
    command: &str,
    args: &[String],
    env: Option<&Value>,
    warnings: &mut Vec<String>,
) -> bool {
    let env = env.and_then(Value::as_object);
    let is_defined = |name: &str| env.is_some_and(|env| env.keys().any(|key| key.trim() == name));

    let mut unresolved: Vec<String> = Vec::new();
    let mut note = |label: String| {
        if !unresolved.contains(&label) {
            unresolved.push(label);
        }
    };
    let command_is_resolved = !contains_placeholder(command);
    braced_references(command).for_each(|name| note(reference_label(name)));
    for arg in args {
        braced_references(arg)
            .filter(|name| !is_defined(name))
            .for_each(|name| note(reference_label(name)));
    }
    if std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .any(is_env_reference)
    {
        note("$env:\u{2026}".to_owned());
    }
    if unresolved.is_empty() {
        return true;
    }

    let labels: Vec<&str> = unresolved.iter().map(String::as_str).collect();
    // A shell can only expand `args`; `command` is the program that Shale starts itself.
    let shell_hint = if command_is_resolved {
        " If a shell in this command expands it, you can enable the server as it is."
    } else {
        ""
    };
    // Other processes can read `args`, so this must not suggest typing a secret there.
    warnings.push(format!(
        "`command` or `args` contain {}, which Shale does not expand; imported disabled.{shell_hint} Otherwise correct paths before enabling it, and put secrets only in env vars, never in `args`",
        quoted_list(&labels)
    ));
    false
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
    let mut unset_names = Vec::new();
    let mut warnings = Vec::new();
    let enabled = entry_enabled(obj);

    warn_unsupported_fields(obj, &mut warnings);

    let explicit_type = explicit_transport_type(obj);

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
        let (url, secret_url) = partition_url(validate_mcp_url(name, raw_url)?);
        let (headers, secret_headers) =
            partition_headers_map(name, obj.get("headers"), &mut unset_names, &mut warnings)?;
        let (_, secret_env_vars) =
            partition_env_map(name, obj.get("env"), &mut unset_names, &mut warnings)?;
        let enabled =
            remote_transport_is_supported(explicit_type.as_deref(), &mut warnings) && enabled;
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
            secret_args: BTreeMap::new(),
            secret_url,
            unset_names,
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
    let (env, secret_env_vars) =
        partition_env_map(name, obj.get("env"), &mut unset_names, &mut warnings)?;
    let enabled =
        launch_command_is_resolved(&command, &args, obj.get("env"), &mut warnings) && enabled;
    // Only after the check above, which must see the arguments as they are.
    let (args, secret_args) = partition_args(args, &mut warnings);

    Ok(ImportedMcpServer {
        id: slugify(name),
        name: name.to_owned(),
        source,
        transport: ImportedMcpTransport::Stdio { command, args, env },
        enabled,
        secret_env_vars,
        secret_headers: BTreeMap::new(),
        secret_args,
        secret_url: None,
        unset_names,
        warnings,
    })
}

/// Longest list of skipped entries quoted in one error message.
const MAX_SKIPPED_IN_ERROR: usize = 5;

/// Longest quote of one skipped entry, which can hold any value from the file.
const MAX_SKIPPED_ENTRY_CHARS: usize = 1_000;

/// Message of `err` without the "invalid configuration" prefix, for use inside a warning.
pub(super) fn entry_error_message(err: ProviderError) -> String {
    match err {
        ProviderError::InvalidConfig(message) => message,
        other => other.to_string(),
    }
}

/// Fails an import in which every entry was skipped, so that callers do not report
/// success for a file that contributed nothing.
pub(super) fn nothing_importable_error(label: &str, skipped: &[String]) -> ProviderError {
    let mut message = format!("{label}: nothing could be imported. ");
    for (index, reason) in skipped.iter().take(MAX_SKIPPED_IN_ERROR).enumerate() {
        if index > 0 {
            message.push_str("; ");
        }
        message.extend(reason.chars().take(MAX_SKIPPED_ENTRY_CHARS));
        if reason.chars().nth(MAX_SKIPPED_ENTRY_CHARS).is_some() {
            message.push('\u{2026}');
        }
    }
    if skipped.len() > MAX_SKIPPED_IN_ERROR {
        message.push_str(&format!(
            "; and {} more",
            skipped.len() - MAX_SKIPPED_IN_ERROR
        ));
    }
    ProviderError::InvalidConfig(message)
}

/// Parses every entry of a server map independently: an entry that `parse` rejects adds
/// one message to `skipped` and does not affect its siblings.
pub(super) fn parse_server_map(
    servers_map: &Map<String, Value>,
    skipped: &mut Vec<String>,
    parse: impl Fn(&str, &Value) -> Result<ImportedMcpServer, ProviderError>,
) -> Vec<ImportedMcpServer> {
    let mut servers = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        match parse(name, entry) {
            Ok(server) => servers.push(server),
            Err(err) => skipped.push(format!("Skipped {}", entry_error_message(err))),
        }
    }
    servers
}

/// Servers parsed from one MCP-only config, with one warning per skipped entry.
pub(super) type McpServersWithWarnings = (Vec<ImportedMcpServer>, Vec<String>);

pub(super) fn import_server_map(
    label: &str,
    source: ExternalAppKind,
    servers_map: &Map<String, Value>,
    allow_http: bool,
) -> Result<McpServersWithWarnings, ProviderError> {
    let mut skipped = Vec::new();
    let servers = parse_server_map(servers_map, &mut skipped, |name, entry| {
        parse_mcp_entry(source, name, entry, allow_http)
    });
    if servers.is_empty() && !skipped.is_empty() {
        return Err(nothing_importable_error(label, &skipped));
    }
    Ok((servers, skipped))
}
