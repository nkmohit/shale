//! Recognizes secrets in imported settings and separates them from the rest.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use shale_core::mcp_credentials::{mask_args, mask_url_path};
use shale_core::provider::{ProviderKind, SecretKey};
use shale_net::has_control_chars;
use url::Url;

use crate::error::ProviderError;

use super::endpoints::{is_endpoint_keychain_account, is_loopback_url};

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

/// Returns `true` if `value` contains an unresolved IDE variable reference
/// (`${input:id}`, `${env:NAME}`, `${workspaceFolder}`, ...) anywhere in the string,
/// or is a `$env:NAME` reference. Shale does not expand these, so such a value is
/// never usable as a credential or setting.
pub(super) fn contains_placeholder(value: &str) -> bool {
    braced_references(value).next().is_some() || is_env_reference(value)
}

/// Yields the text between the braces of every `${...}` reference in `value`.
pub(super) fn braced_references(value: &str) -> impl Iterator<Item = &str> {
    let mut rest = value;
    std::iter::from_fn(move || {
        let (_, after_open) = rest.split_once("${")?;
        let (reference, after_close) = after_open.split_once('}')?;
        rest = after_close;
        Some(reference)
    })
}

/// Returns `true` if the whole of `value` is a `$env:NAME` reference.
pub(super) fn is_env_reference(value: &str) -> bool {
    value
        .trim()
        .strip_prefix("$env:")
        .is_some_and(|name| !name.is_empty())
}

/// Formats names for a warning as `` `A`, `B` ``.
pub(super) fn quoted_list(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reads an API key from the first of `fields` that is present. An unresolved placeholder
/// is not a key: it is dropped with a warning, because saving it would replace a working
/// key in the keychain. `kind`, `account` and `base_url` are those the entry is saved with.
pub(super) fn import_api_key(
    obj: &Map<String, Value>,
    fields: [&str; 2],
    kind: ProviderKind,
    account: &str,
    base_url: &str,
    warnings: &mut Vec<String>,
) -> Option<SecretKey> {
    const OWN_KEY_HINT: &str = "it has its own base URL, so Shale does not send it a key saved for another address; if it needs a key and none is stored for it yet, enter one in Shale settings";

    let has_own_account = is_endpoint_keychain_account(account);
    let source = fields
        .into_iter()
        .find_map(|field| obj.get(field).map(|value| (field, value)))
        .and_then(|(field, value)| Some((field, value.as_str()?.trim())))
        .filter(|(_, key)| !key.is_empty());
    match source {
        Some((field, key)) if contains_placeholder(key) => {
            warnings.push(if has_own_account {
                format!(
                    "`{field}` is an unresolved placeholder and was not saved; {OWN_KEY_HINT}"
                )
            } else {
                format!(
                    "`{field}` is an unresolved placeholder and was not saved; if no key is stored yet, enter it in Shale settings"
                )
            });
            None
        }
        Some((_, key)) => Some(SecretKey::new(key)),
        None => {
            // Local servers usually need no key, but the client of a cloud provider such as
            // OpenAI refuses to send a request without one, even to a loopback address.
            let is_keyless = matches!(
                kind,
                ProviderKind::OpenAiCompatible | ProviderKind::Ollama | ProviderKind::LmStudio
            ) && Url::parse(base_url).is_ok_and(|url| is_loopback_url(&url));
            if has_own_account && !is_keyless {
                warnings.push(format!("imported without an API key; {OWN_KEY_HINT}"));
            }
            None
        }
    }
}

const ARG_CREDENTIAL_WARNING: &str = "a command-line argument contains a credential, which other local processes can read while the server runs; use an environment variable if the server supports one";

/// Masks arguments that contain credentials and returns their full text by
/// position.
pub(super) fn partition_args(
    args: Vec<String>,
    warnings: &mut Vec<String>,
) -> (Vec<String>, BTreeMap<usize, SecretKey>) {
    let masked = mask_args(&args);
    let secrets: BTreeMap<usize, SecretKey> = args
        .into_iter()
        .zip(&masked)
        .enumerate()
        .filter(|(_, (arg, masked))| arg != *masked)
        .map(|(index, (arg, _))| (index, SecretKey::new(arg)))
        .collect();
    if !secrets.is_empty() {
        warnings.push(ARG_CREDENTIAL_WARNING.to_owned());
    }
    (masked, secrets)
}

/// Masks a URL whose path contains a credential and returns the full URL.
pub(super) fn partition_url(url: String) -> (String, Option<SecretKey>) {
    let masked = mask_url_path(&url);
    if masked == url {
        (url, None)
    } else {
        (masked, Some(SecretKey::new(url)))
    }
}

pub(super) type PartitionedMap = (BTreeMap<String, String>, BTreeMap<String, SecretKey>);

pub(super) fn partition_env_map(
    server_name: &str,
    value: Option<&Value>,
    unset_names: &mut Vec<String>,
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
    // Reported as one warning per reason, so that a server with many variables stays readable.
    let mut null_names = Vec::new();
    let mut placeholder_names = Vec::new();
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
            // VS Code uses `null` for "do not set this variable".
            Value::Null => {
                null_names.push(key);
                continue;
            }
            _ => {
                return Err(ProviderError::InvalidConfig(format!(
                    "MCP server `{server_name}`: env var `{key}` must be a string, number, or boolean"
                )));
            }
        };
        if contains_placeholder(&val_str) {
            placeholder_names.push(key);
            continue;
        }
        if is_secret_env_key(key) || looks_like_secret_value(&val_str) {
            secrets.insert(key.to_owned(), SecretKey::new(val_str));
        } else {
            plain.insert(key.to_owned(), val_str);
        }
    }
    unset_names.extend(
        null_names
            .iter()
            .chain(&placeholder_names)
            .map(|n| (*n).to_owned()),
    );
    if !null_names.is_empty() {
        warnings.push(format!(
            "env {} left unset (null in the source file)",
            quoted_list(&null_names)
        ));
    }
    if !placeholder_names.is_empty() {
        warnings.push(format!(
            "env {} left unset (unresolved IDE placeholder); set the value in Shale settings",
            quoted_list(&placeholder_names)
        ));
    }
    Ok((plain, secrets))
}

pub(super) fn partition_headers_map(
    server_name: &str,
    value: Option<&Value>,
    unset_names: &mut Vec<String>,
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
    let mut placeholder_names = Vec::new();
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
        if contains_placeholder(val_str) {
            placeholder_names.push(name);
            continue;
        }
        if is_secret_header_name(name) || looks_like_secret_value(val_str) {
            secrets.insert(name.to_owned(), SecretKey::new(val_str));
        } else {
            plain.insert(name.to_owned(), val_str.to_owned());
        }
    }
    unset_names.extend(placeholder_names.iter().map(|n| (*n).to_owned()));
    if !placeholder_names.is_empty() {
        warnings.push(format!(
            "header {} left unset (unresolved IDE placeholder); set the value in Shale settings",
            quoted_list(&placeholder_names)
        ));
    }
    Ok((plain, secrets))
}
