//! Clean-room, read-only external config importers for switching to Shale in seconds.
//!
//! Parses MCP server definitions and model/provider configurations from:
//! - Claude Desktop (`claude_desktop_config.json`)
//! - Cursor (`.cursor/mcp.json`)
//! - VS Code (`.vscode/mcp.json`)
//! - Zed (`settings.json` — `context_servers` and `language_models`)
//! - Continue (`~/.continue/config.yaml`, `.continue/mcpServers/*.yaml`, and the
//!   deprecated `~/.continue/config.json` — models and MCP servers)
//!
//! # Security Guarantees
//! - **Read-only & explicit**: [`default_external_config_paths`] only returns
//!   candidate file locations as metadata and never touches the filesystem.
//! - **Zero plaintext secret persistence**: Secret-looking environment variables,
//!   HTTP headers, and provider `apiKey` fields are stripped from non-secret
//!   configs and isolated inside [`SecretKey`] wrappers so callers persist them
//!   exclusively in the OS keychain.
//! - **Redacted diagnostics**: Every struct's [`fmt::Debug`] implementation and
//!   every returned [`ProviderError`] scrubs credentials.
//! - **SSRF & scheme guards**: Remote HTTP/SSE MCP endpoints and imported
//!   provider base URLs are validated to block link-local/cloud metadata hosts,
//!   embedded URL credentials, and plaintext non-loopback `http://`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use shale_core::ids::ProviderId;
use shale_core::mcp::{McpServerConfig, McpTransport};
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};
use url::Url;

use crate::error::{ProviderError, REDACTED, redact};
use crate::http::validate_base_url;
use crate::presets::{find_provider_preset, find_provider_preset_by_url};
use crate::yaml_config::parse_yaml_mapping;

/// Maximum input JSON/JSONC/YAML byte length accepted by any config importer (4 MiB).
pub const MAX_CONFIG_IMPORT_BYTES: usize = 4 * 1024 * 1024;

/// External desktop app or IDE configuration format supported for import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAppKind {
    ClaudeDesktop,
    Cursor,
    VsCode,
    Zed,
    Continue,
}

impl ExternalAppKind {
    /// Human-readable application name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Cursor => "Cursor",
            Self::VsCode => "VS Code",
            Self::Zed => "Zed",
            Self::Continue => "Continue",
        }
    }
}

/// Target operating system for resolving standard external config locations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetPlatform {
    MacOs,
    Linux,
    Windows,
}

/// Candidate external configuration file location returned as read-only metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalConfigCandidate {
    /// External application owning this configuration file.
    pub app: ExternalAppKind,
    /// Human-readable display label.
    pub display_name: String,
    /// Target OS platform for this candidate path.
    pub platform: TargetPlatform,
    /// Platform-standard candidate path (never opened automatically).
    pub path: PathBuf,
    /// Concise description of what can be imported from this file.
    pub description: String,
}

/// Secret-free transport configuration for an imported MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImportedMcpTransport {
    /// Local JSON-RPC stdio server with only non-secret environment variables.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// Non-secret environment variables safe to store in regular config.
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Streamable HTTP or SSE MCP server with only non-secret headers.
    Http {
        url: String,
        /// Non-secret HTTP headers safe to store in regular config.
        #[serde(default)]
        headers: BTreeMap<String, String>,
        /// Optional transport hint from source config (e.g. `"sse"`, `"http"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol_hint: Option<String>,
    },
}

/// An MCP server definition imported from an external desktop app or IDE.
///
/// Secret-looking environment variables and HTTP headers are separated into
/// [`Self::secret_env_vars`] and [`Self::secret_headers`] wrapped in [`SecretKey`]
/// so callers store them exclusively in the OS keychain.
#[derive(Clone, PartialEq, Eq)]
pub struct ImportedMcpServer {
    /// Sanitized lowercase identifier derived from the server key.
    pub id: String,
    /// Original server name from the external config.
    pub name: String,
    /// External application this server was imported from.
    pub source: ExternalAppKind,
    /// Secret-free transport details.
    pub transport: ImportedMcpTransport,
    /// Whether the server is enabled (`false` when explicitly disabled in source).
    pub enabled: bool,
    /// Secret-looking environment variables (`KEY -> SecretKey`) for OS keychain storage ONLY.
    pub secret_env_vars: BTreeMap<String, SecretKey>,
    /// Secret-looking HTTP headers (`Header -> SecretKey`) for OS keychain storage ONLY.
    pub secret_headers: BTreeMap<String, SecretKey>,
    /// Non-fatal warnings encountered while parsing this entry.
    pub warnings: Vec<String>,
}

impl fmt::Debug for ImportedMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_env: BTreeMap<&str, &str> = self
            .secret_env_vars
            .keys()
            .map(|k| (k.as_str(), REDACTED))
            .collect();
        let redacted_headers: BTreeMap<&str, &str> = self
            .secret_headers
            .keys()
            .map(|k| (k.as_str(), REDACTED))
            .collect();
        f.debug_struct("ImportedMcpServer")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("source", &self.source)
            .field("transport", &self.transport)
            .field("enabled", &self.enabled)
            .field("secret_env_vars", &redacted_env)
            .field("secret_headers", &redacted_headers)
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl ImportedMcpServer {
    /// Converts this imported entry into a secret-free [`McpServerConfig`].
    ///
    /// Secret env vars and secret headers are intentionally excluded; store them
    /// in the OS keychain using [`Self::keychain_account_for_env`] and
    /// [`Self::keychain_account_for_header`].
    #[must_use]
    pub fn to_mcp_server_config(&self) -> McpServerConfig {
        let transport = match &self.transport {
            ImportedMcpTransport::Stdio { command, args, env } => McpTransport::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
            },
            ImportedMcpTransport::Http { url, headers, .. } => McpTransport::Http {
                url: url.clone(),
                headers: headers.clone(),
            },
        };
        McpServerConfig {
            id: self.id.clone(),
            name: self.name.clone(),
            transport,
            enabled: self.enabled,
            tool_timeout_secs: None,
        }
    }

    /// Recommended OS keychain account identifier for an extracted secret env var.
    #[must_use]
    pub fn keychain_account_for_env(&self, env_key: &str) -> String {
        format!("mcp:{}:env:{}", self.id, slugify(env_key))
    }

    /// Recommended OS keychain account identifier for an extracted secret HTTP header.
    #[must_use]
    pub fn keychain_account_for_header(&self, header_name: &str) -> String {
        format!("mcp:{}:header:{}", self.id, slugify(header_name))
    }
}

/// An LLM provider/model configuration imported from an external IDE config
/// (such as Zed `settings.json` or Continue `config.yaml`).
///
/// Any embedded API key is stripped from non-secret config and isolated in
/// [`Self::api_key`] as a [`SecretKey`].
#[derive(Clone, PartialEq, Eq)]
pub struct ImportedProviderModel {
    /// Human-readable label or title from the external config.
    pub title: String,
    /// External application format this model entry came from.
    pub source: ExternalAppKind,
    /// Matched Shale built-in preset ID (e.g. `"groq"`, `"deepseek"`, `"ollama"`), if recognized.
    pub preset_id: Option<String>,
    /// Mapped Shale [`ProviderKind`].
    pub provider_kind: ProviderKind,
    /// Validated API base URL (if provided or resolved from a preset/provider default).
    pub base_url: Option<String>,
    /// Model identifier (e.g. `"llama-3.3-70b-versatile"`).
    pub model_id: String,
    /// Recommended OS keychain account identifier for storing [`Self::api_key`].
    pub keychain_account: String,
    /// Isolated API key wrapped in [`SecretKey`] (never serialized or logged).
    pub api_key: Option<SecretKey>,
    /// Non-fatal warnings encountered while importing this entry.
    pub warnings: Vec<String>,
}

impl fmt::Debug for ImportedProviderModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedProviderModel")
            .field("title", &self.title)
            .field("source", &self.source)
            .field("preset_id", &self.preset_id)
            .field("provider_kind", &self.provider_kind)
            .field("base_url", &self.base_url)
            .field("model_id", &self.model_id)
            .field("keychain_account", &self.keychain_account)
            .field("has_api_key", &self.api_key.is_some())
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl ImportedProviderModel {
    /// Converts this imported model's provider settings into a secret-free
    /// [`ProviderConfig`] ready for [`crate::build_provider`].
    ///
    /// Returns `None` if no valid `base_url` is available for `OpenAiCompatible`.
    #[must_use]
    pub fn to_provider_config(&self) -> Option<ProviderConfig> {
        let base_url = self
            .base_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| {
                let default_url = self.provider_kind.default_base_url();
                if default_url.is_empty() {
                    None
                } else {
                    Some(default_url.to_owned())
                }
            })?;
        Some(ProviderConfig {
            id: ProviderId::new(),
            kind: self.provider_kind,
            display_name: self.title.clone(),
            base_url,
            enabled: true,
            keychain_account: self.keychain_account.clone(),
        })
    }
}

/// Combined import result for a Zed `settings.json` file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ZedSettingsImport {
    /// MCP servers parsed from Zed's `context_servers` map.
    pub mcp_servers: Vec<ImportedMcpServer>,
    /// Provider/model entries parsed from Zed's `language_models` map.
    pub provider_models: Vec<ImportedProviderModel>,
    /// Non-fatal top-level warnings.
    pub warnings: Vec<String>,
}

/// Combined import result for a Continue configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContinueConfigImport {
    /// MCP servers from `mcpServers` or `experimental.modelContextProtocolServers`.
    pub mcp_servers: Vec<ImportedMcpServer>,
    /// Provider/model entries from the `models` array.
    pub provider_models: Vec<ImportedProviderModel>,
    /// Non-fatal warnings about entries that were skipped.
    pub warnings: Vec<String>,
}

/// Unified import bundle returned by [`detect_and_import_external_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalConfigImport {
    /// Detected external application format.
    pub source: ExternalAppKind,
    /// Imported MCP server definitions (secrets separated).
    pub mcp_servers: Vec<ImportedMcpServer>,
    /// Imported LLM provider/model definitions (API keys isolated).
    pub provider_models: Vec<ImportedProviderModel>,
    /// Non-fatal warnings across the imported config.
    pub warnings: Vec<String>,
}

impl ExternalConfigImport {
    /// Collects config-level, MCP server and model warnings for display, each
    /// prefixed with the entry it belongs to. Warnings never contain secrets.
    #[must_use]
    pub fn all_warnings(&self) -> Vec<String> {
        let servers = self.mcp_servers.iter().flat_map(|server| {
            server
                .warnings
                .iter()
                .map(move |warning| format!("MCP server `{}`: {warning}", server.name))
        });
        let models = self.provider_models.iter().flat_map(|model| {
            model
                .warnings
                .iter()
                .map(move |warning| format!("model `{}`: {warning}", model.title))
        });
        self.warnings
            .iter()
            .cloned()
            .chain(servers)
            .chain(models)
            .collect()
    }
}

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

fn is_placeholder_reference(value: &str) -> bool {
    let trimmed = value.trim();
    (trimmed.starts_with("${") && trimmed.ends_with('}'))
        || (trimmed.starts_with("$env:") && trimmed.len() > 5)
}

fn slugify(raw: &str) -> String {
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

fn has_control_chars(s: &str) -> bool {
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
fn validate_mcp_url(server_name: &str, raw: &str) -> Result<String, ProviderError> {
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

fn parse_config_root(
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

/// Parses `raw` as JSON(C) when it looks like a JSON document and as YAML otherwise.
///
/// The content decides rather than the file extension because callers may have no
/// path, and a JSON root always starts with a bracket.
fn parse_json_or_yaml_root(label: &str, raw: &str) -> Result<Map<String, Value>, ProviderError> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim_start();
    // JSONC files may open with a `//` or `/*` comment; YAML comments use `#`.
    if text.starts_with(['{', '[']) || text.starts_with("//") || text.starts_with("/*") {
        parse_config_root(label, raw, true)
    } else {
        parse_yaml_mapping(label, raw)
    }
}

fn parse_string_vec(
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

fn partition_env_map(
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

fn partition_headers_map(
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

fn entry_enabled(obj: &Map<String, Value>) -> bool {
    if obj
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    obj.get("enabled").and_then(Value::as_bool).unwrap_or(true)
}

fn parse_mcp_entry(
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

// ---------------------------------------------------------------------------
// 1. Claude Desktop (`claude_desktop_config.json`)
// ---------------------------------------------------------------------------

/// Parses a Claude Desktop `claude_desktop_config.json` document (`mcpServers` map)
/// into secret-separated [`ImportedMcpServer`] definitions.
///
/// Secret-looking environment variables (e.g. `GITHUB_PERSONAL_ACCESS_TOKEN`,
/// `OPENAI_API_KEY`, `DATABASE_URL`, or token-shaped values) are moved into
/// [`ImportedMcpServer::secret_env_vars`] as [`SecretKey`]s so callers store
/// them exclusively in the OS keychain.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `mcpServers` map, or invalid server entries.
pub fn import_claude_desktop_mcp_json(
    json_str: &str,
) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    let root = parse_config_root("Claude Desktop config", json_str, false)?;
    let Some(servers_val) = root.get("mcpServers") else {
        return Err(ProviderError::InvalidConfig(
            "Claude Desktop config: missing `mcpServers` object".to_owned(),
        ));
    };
    let Some(servers_map) = servers_val.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "Claude Desktop config: `mcpServers` must be a JSON object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        out.push(parse_mcp_entry(
            ExternalAppKind::ClaudeDesktop,
            name,
            entry,
            false,
        )?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 2. Cursor (`.cursor/mcp.json`)
// ---------------------------------------------------------------------------

/// Parses a Cursor `.cursor/mcp.json` document (`mcpServers` map) supporting
/// both stdio and HTTP/SSE MCP server definitions.
///
/// Secret environment variables and secret HTTP headers (e.g. `Authorization`,
/// `x-api-key`) are isolated in [`SecretKey`]s.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `mcpServers` object, invalid entries, or unsafe HTTP URLs.
pub fn import_cursor_mcp_json(json_str: &str) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    let root = parse_config_root("Cursor MCP config", json_str, true)?;
    let Some(servers_val) = root.get("mcpServers") else {
        return Err(ProviderError::InvalidConfig(
            "Cursor MCP config: missing `mcpServers` object".to_owned(),
        ));
    };
    let Some(servers_map) = servers_val.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "Cursor MCP config: `mcpServers` must be a JSON object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        out.push(parse_mcp_entry(ExternalAppKind::Cursor, name, entry, true)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 3. VS Code (`.vscode/mcp.json`)
// ---------------------------------------------------------------------------

/// Parses a VS Code `.vscode/mcp.json` document (`servers` map, or nested
/// `mcp.servers` from `settings.json`) supporting stdio and HTTP/SSE servers
/// as well as JSONC comments and trailing commas.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `servers` map, invalid entries, or unsafe HTTP URLs.
pub fn import_vscode_mcp_json(json_str: &str) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    let root = parse_config_root("VS Code MCP config", json_str, true)?;
    let servers_val = root
        .get("servers")
        .or_else(|| root.get("mcp").and_then(|m| m.get("servers")));
    let Some(servers_val) = servers_val else {
        return Err(ProviderError::InvalidConfig(
            "VS Code MCP config: missing `servers` object".to_owned(),
        ));
    };
    let Some(servers_map) = servers_val.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "VS Code MCP config: `servers` must be a JSON object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        out.push(parse_mcp_entry(ExternalAppKind::VsCode, name, entry, true)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 4. Zed (`settings.json` — `context_servers` + `language_models`)
// ---------------------------------------------------------------------------

/// Parses a Zed `settings.json` (JSONC) document, extracting both MCP
/// `context_servers` (flat or nested `command` object, plus remote `url`)
/// and `language_models` (`openai_compatible`, `ollama`, `openai`, `anthropic`,
/// `google`).
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON or invalid
/// server/provider definitions.
pub fn import_zed_settings_json(json_str: &str) -> Result<ZedSettingsImport, ProviderError> {
    let root = parse_config_root("Zed settings", json_str, true)?;
    let mut result = ZedSettingsImport::default();

    if let Some(ctx_val) = root.get("context_servers") {
        let Some(ctx_map) = ctx_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `context_servers` must be a JSON object".to_owned(),
            ));
        };
        for (name, entry) in ctx_map {
            result
                .mcp_servers
                .push(parse_zed_context_server(name, entry)?);
        }
    }

    if let Some(lm_val) = root.get("language_models") {
        let Some(lm_map) = lm_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `language_models` must be a JSON object".to_owned(),
            ));
        };
        parse_zed_language_models(lm_map, &mut result.provider_models, &mut result.warnings)?;
    }

    Ok(result)
}

fn parse_zed_context_server(name: &str, entry: &Value) -> Result<ImportedMcpServer, ProviderError> {
    let Some(obj) = entry.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed context server `{name}`: configuration must be a JSON object"
        )));
    };
    let enabled = entry_enabled(obj);
    let mut warnings = Vec::new();

    // Remote HTTP/SSE server
    if let Some(raw_url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let url = validate_mcp_url(name, raw_url)?;
        let (headers, secret_headers) =
            partition_headers_map(name, obj.get("headers"), &mut warnings)?;
        let (_, secret_env_vars) = partition_env_map(name, obj.get("env"), &mut warnings)?;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source: ExternalAppKind::Zed,
            transport: ImportedMcpTransport::Http {
                url,
                headers,
                protocol_hint: obj
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase()),
            },
            enabled,
            secret_env_vars,
            secret_headers,
            warnings,
        });
    }

    // Classic Zed nested shape: { "command": { "path": "...", "args": [...], "env": {...} } }
    if let Some(cmd_obj) = obj.get("command").and_then(Value::as_object) {
        let Some(path) = cmd_obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed context server `{name}`: `command.path` must be a non-empty string"
            )));
        };
        if has_control_chars(path) {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed context server `{name}`: `command.path` must not contain control characters"
            )));
        }
        let args = parse_string_vec(name, "command.args", cmd_obj.get("args"))?;
        let env_source = cmd_obj.get("env").or_else(|| obj.get("env"));
        let (env, secret_env_vars) = partition_env_map(name, env_source, &mut warnings)?;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source: ExternalAppKind::Zed,
            transport: ImportedMcpTransport::Stdio {
                command: path.to_owned(),
                args,
                env,
            },
            enabled,
            secret_env_vars,
            secret_headers: BTreeMap::new(),
            warnings,
        });
    }

    // Flat Zed shape: { "command": "npx", "args": [...], "env": {...} }
    parse_mcp_entry(ExternalAppKind::Zed, name, entry, true)
}

fn parse_zed_language_models(
    lm_map: &Map<String, Value>,
    out: &mut Vec<ImportedProviderModel>,
    warnings: &mut Vec<String>,
) -> Result<(), ProviderError> {
    if let Some(compat_val) = lm_map.get("openai_compatible") {
        let Some(compat_map) = compat_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `language_models.openai_compatible` must be an object".to_owned(),
            ));
        };
        for (provider_name, cfg_val) in compat_map {
            let Some(cfg_obj) = cfg_val.as_object() else {
                return Err(ProviderError::InvalidConfig(format!(
                    "Zed language_models.openai_compatible.`{provider_name}` must be an object"
                )));
            };
            extract_zed_provider_models(
                provider_name,
                ProviderKind::OpenAiCompatible,
                cfg_obj,
                out,
                warnings,
            )?;
        }
    }

    for (key, default_kind) in [
        ("ollama", ProviderKind::Ollama),
        ("lmstudio", ProviderKind::LmStudio),
        ("openai", ProviderKind::OpenAi),
        ("anthropic", ProviderKind::Anthropic),
        ("google", ProviderKind::Google),
        ("open_router", ProviderKind::OpenRouter),
        ("openrouter", ProviderKind::OpenRouter),
    ] {
        if let Some(cfg_val) = lm_map.get(key) {
            let Some(cfg_obj) = cfg_val.as_object() else {
                return Err(ProviderError::InvalidConfig(format!(
                    "Zed settings: `language_models.{key}` must be an object"
                )));
            };
            extract_zed_provider_models(key, default_kind, cfg_obj, out, warnings)?;
        }
    }

    Ok(())
}

fn extract_zed_provider_models(
    provider_label: &str,
    fallback_kind: ProviderKind,
    cfg_obj: &Map<String, Value>,
    out: &mut Vec<ImportedProviderModel>,
    top_warnings: &mut Vec<String>,
) -> Result<(), ProviderError> {
    let raw_api_url = cfg_obj
        .get("api_url")
        .or_else(|| cfg_obj.get("base_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let matched_preset = raw_api_url
        .and_then(find_provider_preset_by_url)
        .or_else(|| find_provider_preset(provider_label));

    let provider_kind = matched_preset
        .as_ref()
        .map(|p| p.kind)
        .unwrap_or(fallback_kind);

    let validated_url = if let Some(raw_url) = raw_api_url {
        let checked = validate_base_url(provider_kind, raw_url, false)?;
        Some(checked.url)
    } else if let Some(preset) = &matched_preset {
        Some(preset.base_url.clone())
    } else {
        let def = provider_kind.default_base_url();
        if def.is_empty() {
            None
        } else {
            Some(def.to_owned())
        }
    };

    let api_key = cfg_obj
        .get("api_key")
        .or_else(|| cfg_obj.get("apiKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(SecretKey::new);

    let keychain_account = matched_preset
        .as_ref()
        .map(|p| p.keychain_account.clone())
        .unwrap_or_else(|| {
            if provider_kind == ProviderKind::OpenAiCompatible {
                format!("provider:{}", slugify(provider_label))
            } else {
                provider_kind.default_keychain_account().to_owned()
            }
        });

    let preset_id = matched_preset.as_ref().map(|p| p.id.clone());

    let Some(models_val) = cfg_obj.get("available_models") else {
        // Provider configured without explicit model list — emit one placeholder entry if URL exists.
        if validated_url.is_some() {
            let default_model = matched_preset
                .as_ref()
                .and_then(|p| p.default_models.first().map(|m| m.id.clone()))
                .unwrap_or_default();
            out.push(ImportedProviderModel {
                title: provider_label.to_owned(),
                source: ExternalAppKind::Zed,
                preset_id,
                provider_kind,
                base_url: validated_url,
                model_id: default_model,
                keychain_account,
                api_key,
                warnings: Vec::new(),
            });
        }
        return Ok(());
    };

    let Some(models_arr) = models_val.as_array() else {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed settings: `{provider_label}.available_models` must be an array"
        )));
    };

    if models_arr.is_empty() {
        top_warnings.push(format!(
            "Zed language model `{provider_label}` had an empty `available_models` array"
        ));
    }

    for item in models_arr {
        let Some(model_obj) = item.as_object() else {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed settings: `{provider_label}.available_models` entries must be objects"
            )));
        };
        let Some(model_id) = model_obj
            .get("name")
            .or_else(|| model_obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed settings: `{provider_label}.available_models` entry missing non-empty `name`"
            )));
        };
        let display_title = model_obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("{provider_label} / {model_id}"),
                ToOwned::to_owned,
            );
        out.push(ImportedProviderModel {
            title: display_title,
            source: ExternalAppKind::Zed,
            preset_id: preset_id.clone(),
            provider_kind,
            base_url: validated_url.clone(),
            model_id: model_id.to_owned(),
            keychain_account: keychain_account.clone(),
            api_key: api_key.clone(),
            warnings: Vec::new(),
        });
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// 5. Continue (`~/.continue/config.yaml` and the deprecated `config.json`)
// ---------------------------------------------------------------------------

/// Parses a Continue configuration file, in the current YAML format or the
/// deprecated `config.json` format, importing both models and MCP servers.
///
/// MCP servers are read from `mcpServers` and from the legacy
/// `experimental.modelContextProtocolServers` array. An MCP server that cannot be
/// imported is skipped with a warning so that it does not block the models.
///
/// Continue template references such as `${{ secrets.NAME }}` are never stored:
/// the setting is left unset and a warning names it.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed input, invalid model
/// entries, or when the file holds nothing that can be imported.
pub fn import_continue_config(config_text: &str) -> Result<ContinueConfigImport, ProviderError> {
    let root = parse_json_or_yaml_root("Continue config", config_text)?;
    let mut result = ContinueConfigImport::default();

    if let Some(models) = root.get("models").filter(|v| !v.is_null()) {
        result.provider_models = parse_continue_models(models, &mut result.warnings)?;
    }
    if let Some(servers) = root.get("mcpServers").filter(|v| !v.is_null()) {
        parse_continue_mcp_servers("mcpServers", servers, &mut result)?;
    }
    if let Some(servers) = legacy_continue_mcp_servers(&root) {
        parse_continue_mcp_servers(
            "experimental.modelContextProtocolServers",
            servers,
            &mut result,
        )?;
    }

    make_mcp_ids_unique(&mut result.mcp_servers);

    if result.provider_models.is_empty() && result.mcp_servers.is_empty() {
        let reason = match result.warnings.as_slice() {
            [] => "no `models` or `mcpServers` entries found".to_owned(),
            [only] => only.clone(),
            [first, rest @ ..] => format!("{first}; and {} more problems", rest.len()),
        };
        return Err(ProviderError::InvalidConfig(format!(
            "Continue config: nothing to import ({reason})"
        )));
    }
    Ok(result)
}

/// Parses only the `models` array of a deprecated Continue `config.json`,
/// mapping recognized providers to built-in presets and isolating every
/// `apiKey` inside a [`SecretKey`]. Use [`import_continue_config`] to import MCP
/// servers as well.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing `models`
/// array, or invalid model/URL entries.
pub fn import_continue_config_json(
    json_str: &str,
) -> Result<Vec<ImportedProviderModel>, ProviderError> {
    let root = parse_config_root("Continue config", json_str, true)?;
    let Some(models_val) = root.get("models") else {
        return Err(ProviderError::InvalidConfig(
            "Continue config: missing `models` array".to_owned(),
        ));
    };
    parse_continue_models(models_val, &mut Vec::new())
}

/// Returns `true` if `value` contains a Continue template reference such as
/// `${{ secrets.OPENAI_API_KEY }}`, which only Continue can resolve.
fn has_continue_template(value: &str) -> bool {
    value.contains("${{")
}

fn legacy_continue_mcp_servers(root: &Map<String, Value>) -> Option<&Value> {
    root.get("experimental")
        .and_then(|experimental| experimental.get("modelContextProtocolServers"))
        .filter(|servers| !servers.is_null())
}

fn parse_continue_mcp_servers(
    field: &str,
    servers: &Value,
    result: &mut ContinueConfigImport,
) -> Result<(), ProviderError> {
    let entries: Vec<(Option<&str>, &Value)> = match servers {
        Value::Array(items) => items
            .iter()
            .map(|item| (item.get("name").and_then(Value::as_str), item))
            .collect(),
        // `.continue/mcpServers/` also accepts JSON files copied from Claude
        // Desktop or Cursor, where servers are keyed by name.
        Value::Object(map) => map
            .iter()
            .map(|(name, entry)| (Some(name.as_str()), entry))
            .collect(),
        _ => {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `{field}` must be an array"
            )));
        }
    };

    for (idx, (name, entry)) in entries.into_iter().enumerate() {
        if entry.get("uses").is_some() {
            result.warnings.push(format!(
                "`{field}[{idx}]` refers to a Continue Hub block, which Shale cannot resolve; it was skipped"
            ));
            continue;
        }
        let name = name.map(str::trim).filter(|n| !n.is_empty()).map_or_else(
            // Legacy entries have no name.
            || format!("Continue MCP {}", idx + 1),
            ToOwned::to_owned,
        );
        match parse_continue_mcp_entry(&name, entry) {
            Ok(server) => result.mcp_servers.push(server),
            Err(ProviderError::InvalidConfig(reason)) => {
                result.warnings.push(format!("{reason}; it was skipped"));
            }
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

/// Array entries may repeat a name, and servers are stored by ID, so a repeated
/// ID would silently replace the earlier server.
///
/// Remembering the next suffix for each ID keeps this linear for a file that
/// repeats one name many thousands of times.
fn make_mcp_ids_unique(servers: &mut [ImportedMcpServer]) {
    let mut taken = HashSet::new();
    let mut next_suffix: HashMap<String, usize> = HashMap::new();
    for server in servers {
        if taken.insert(server.id.clone()) {
            continue;
        }
        let suffix = next_suffix.entry(server.id.clone()).or_insert(2);
        loop {
            let candidate = format!("{}-{suffix}", server.id);
            *suffix += 1;
            if taken.insert(candidate.clone()) {
                server.id = candidate;
                break;
            }
        }
    }
}

/// Converts one Continue MCP entry to the shape shared by the other importers
/// and parses it with [`parse_mcp_entry`].
fn parse_continue_mcp_entry(name: &str, entry: &Value) -> Result<ImportedMcpServer, ProviderError> {
    // Legacy entries nest every field under `transport`.
    let source = match entry.get("transport") {
        Some(transport @ Value::Object(_)) => transport,
        _ => entry,
    };
    let Some(source) = source.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{name}`: configuration must be an object"
        )));
    };
    let mut fields = source.clone();
    // An empty YAML key (`env:`) parses as null and means "not set".
    fields.retain(|_, value| !value.is_null());

    for field in ["command", "url"] {
        if fields
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(has_continue_template)
        {
            return Err(ProviderError::InvalidConfig(format!(
                "MCP server `{name}`: `{field}` uses a Continue template reference that Shale cannot resolve"
            )));
        }
    }

    let mut warnings = Vec::new();
    if fields.contains_key("url") {
        merge_continue_http_auth(&mut fields, &mut warnings);
    }
    unset_continue_templates(&mut fields, "env", "env var", &mut warnings);
    unset_continue_templates(&mut fields, "headers", "header", &mut warnings);

    let args_need_editing = fields
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .any(has_continue_template)
        });

    let mut server = parse_mcp_entry(
        ExternalAppKind::Continue,
        name,
        &Value::Object(fields),
        true,
    )?;
    if args_need_editing {
        // Dropping one argument would change the meaning of its neighbours, so
        // keep the reference but do not launch the server with it.
        server.enabled = false;
        warnings.push(
            "`args` uses a Continue template reference; the server was imported disabled, replace the reference before enabling it"
                .to_owned(),
        );
    }
    warnings.append(&mut server.warnings);
    server.warnings = warnings;
    Ok(server)
}

/// Folds Continue's `requestOptions.headers` and `apiKey` into `headers`, with
/// `apiKey` sent as a bearer token and taking precedence, as Continue does.
fn merge_continue_http_auth(fields: &mut Map<String, Value>, warnings: &mut Vec<String>) {
    let request_headers = fields
        .get("requestOptions")
        .and_then(|options| options.get("headers"))
        .and_then(Value::as_object)
        .cloned();
    let api_key = fields
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(ToOwned::to_owned);
    if request_headers.is_none() && api_key.is_none() {
        return;
    }

    let headers = fields
        .entry("headers")
        .or_insert_with(|| Value::Object(Map::new()));
    // A malformed `headers` value is reported by `parse_mcp_entry`.
    let Some(headers) = headers.as_object_mut() else {
        return;
    };
    for (header, value) in request_headers.into_iter().flatten() {
        headers.entry(header).or_insert(value);
    }
    if let Some(key) = api_key {
        if has_continue_template(&key) {
            warnings.push(
                "`apiKey` uses a Continue template reference and was left unset; add an `Authorization` header in Shale settings"
                    .to_owned(),
            );
        } else {
            headers.retain(|header, _| !header.trim().eq_ignore_ascii_case("authorization"));
            headers.insert(
                "Authorization".to_owned(),
                Value::String(format!("Bearer {key}")),
            );
        }
    }
}

/// Removes every entry of `fields[map_field]` whose value contains a Continue
/// template reference, so the literal is never stored as if it were the value.
fn unset_continue_templates(
    fields: &mut Map<String, Value>,
    map_field: &str,
    label: &str,
    warnings: &mut Vec<String>,
) {
    let Some(entries) = fields.get_mut(map_field).and_then(Value::as_object_mut) else {
        return;
    };
    entries.retain(|key, value| {
        let is_template = value.as_str().is_some_and(has_continue_template);
        if is_template {
            warnings.push(format!(
                "{label} `{key}` uses a Continue template reference and was left unset; configure its value in Shale settings"
            ));
        }
        !is_template
    });
}

/// Reads a non-empty string field of a Continue model under any of `names`,
/// leaving it unset with a warning when it holds a template reference.
fn continue_model_field<'a>(
    model: &'a Map<String, Value>,
    names: [&str; 2],
    warnings: &mut Vec<String>,
) -> Option<&'a str> {
    let value = names
        .iter()
        .find_map(|name| model.get(*name))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if has_continue_template(value) {
        warnings.push(format!(
            "`{}` uses a Continue template reference and was left unset; configure it in Shale settings",
            names[0]
        ));
        return None;
    }
    Some(value)
}

fn parse_continue_models(
    models: &Value,
    skipped: &mut Vec<String>,
) -> Result<Vec<ImportedProviderModel>, ProviderError> {
    let Some(models_arr) = models.as_array() else {
        return Err(ProviderError::InvalidConfig(
            "Continue config: `models` must be an array".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(models_arr.len());
    for (idx, item) in models_arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `models[{idx}]` must be an object"
            )));
        };
        if obj.contains_key("uses") {
            skipped.push(format!(
                "`models[{idx}]` refers to a Continue Hub block, which Shale cannot resolve; it was skipped"
            ));
            continue;
        }
        let Some(provider_raw) = obj
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `models[{idx}]` requires a non-empty `provider` string"
            )));
        };
        let Some(model_id) = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `models[{idx}]` requires a non-empty `model` string"
            )));
        };
        // `config.yaml` calls the label `name`; `config.json` calls it `title`.
        let title = obj
            .get("title")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("{provider_raw} / {model_id}"), ToOwned::to_owned);

        let mut warnings = Vec::new();
        let api_base_raw = continue_model_field(obj, ["apiBase", "api_base"], &mut warnings);
        let api_key =
            continue_model_field(obj, ["apiKey", "api_key"], &mut warnings).map(SecretKey::new);

        let (provider_kind, preset_id, default_base, keychain_account) =
            resolve_continue_provider(provider_raw, api_base_raw, &mut warnings);

        let base_url = if let Some(custom_url) = api_base_raw {
            let validated = validate_base_url(provider_kind, custom_url, api_key.is_some())?;
            Some(validated.url)
        } else {
            default_base
        };

        out.push(ImportedProviderModel {
            title,
            source: ExternalAppKind::Continue,
            preset_id,
            provider_kind,
            base_url,
            model_id: model_id.to_owned(),
            keychain_account,
            api_key,
            warnings,
        });
    }

    Ok(out)
}

fn resolve_continue_provider(
    provider_raw: &str,
    api_base: Option<&str>,
    warnings: &mut Vec<String>,
) -> (ProviderKind, Option<String>, Option<String>, String) {
    let norm = provider_raw.trim().to_ascii_lowercase();

    // If a custom `apiBase` matches a curated preset (e.g. provider="openai" + apiBase="https://api.deepseek.com/v1"),
    // prefer that preset so pricing, docs, and keychain slots line up.
    if let Some(preset) = api_base.and_then(find_provider_preset_by_url) {
        return (
            preset.kind,
            Some(preset.id),
            Some(preset.base_url),
            preset.keychain_account,
        );
    }

    // Native Shale providers first.
    match norm.as_str() {
        "openai" => {
            return (
                ProviderKind::OpenAi,
                None,
                Some(ProviderKind::OpenAi.default_base_url().to_owned()),
                ProviderKind::OpenAi.default_keychain_account().to_owned(),
            );
        }
        "anthropic" => {
            return (
                ProviderKind::Anthropic,
                None,
                Some(ProviderKind::Anthropic.default_base_url().to_owned()),
                ProviderKind::Anthropic
                    .default_keychain_account()
                    .to_owned(),
            );
        }
        "gemini" | "google" | "google-studio" => {
            return (
                ProviderKind::Google,
                None,
                Some(ProviderKind::Google.default_base_url().to_owned()),
                ProviderKind::Google.default_keychain_account().to_owned(),
            );
        }
        "openrouter" | "open-router" => {
            return (
                ProviderKind::OpenRouter,
                None,
                Some(ProviderKind::OpenRouter.default_base_url().to_owned()),
                ProviderKind::OpenRouter
                    .default_keychain_account()
                    .to_owned(),
            );
        }
        _ => {}
    }

    // Check Shale's expanded preset registry (Groq, DeepSeek, Ollama, LM Studio, vLLM, Azure, etc.).
    if let Some(preset) = find_provider_preset(&norm) {
        return (
            preset.kind,
            Some(preset.id),
            Some(preset.base_url),
            preset.keychain_account,
        );
    }

    // Continue-specific aliases.
    let alias_preset = match norm.as_str() {
        "llama.cpp" | "llamafile" => find_provider_preset("llamacpp"),
        "huggingface-inference-api" | "huggingface-tgi" => find_provider_preset("huggingface"),
        "nvidia" => find_provider_preset("nvidia-nim"),
        "azure" => find_provider_preset("azure-openai"),
        _ => None,
    };
    if let Some(preset) = alias_preset {
        return (
            preset.kind,
            Some(preset.id),
            Some(preset.base_url),
            preset.keychain_account,
        );
    }

    warnings.push(format!(
        "unrecognized Continue provider `{provider_raw}`; imported as OpenAI-compatible"
    ));
    (
        ProviderKind::OpenAiCompatible,
        None,
        None,
        format!("provider:{}", slugify(provider_raw)),
    )
}

// ---------------------------------------------------------------------------
// 6. Unified Dispatcher & Platform-Standard Candidate Paths
// ---------------------------------------------------------------------------

fn detect_app_from_path_hint(path_hint: &str) -> Option<ExternalAppKind> {
    let norm = path_hint.trim().replace('\\', "/").to_ascii_lowercase();
    if norm.contains("claude_desktop_config") || norm.contains("/claude/") {
        return Some(ExternalAppKind::ClaudeDesktop);
    }
    if norm.contains(".cursor/") || norm.ends_with(".cursor/mcp.json") || norm.contains("/cursor/")
    {
        return Some(ExternalAppKind::Cursor);
    }
    if norm.contains(".vscode/") || norm.contains("/code/user/mcp.json") || norm.contains("vscode")
    {
        return Some(ExternalAppKind::VsCode);
    }
    if norm.contains("/zed/") || norm.ends_with("zed/settings.json") {
        return Some(ExternalAppKind::Zed);
    }
    if norm.contains(".continue/")
        || norm.contains("/continue/config.json")
        || norm.contains("/continue/config.yaml")
    {
        return Some(ExternalAppKind::Continue);
    }
    None
}

fn detect_app_from_json(root: &Map<String, Value>) -> Option<ExternalAppKind> {
    if root.contains_key("context_servers") || root.contains_key("language_models") {
        return Some(ExternalAppKind::Zed);
    }
    // Only Continue lists models or MCP servers as arrays.
    if root.get("models").is_some_and(Value::is_array)
        || root.get("mcpServers").is_some_and(Value::is_array)
        || legacy_continue_mcp_servers(root).is_some()
    {
        return Some(ExternalAppKind::Continue);
    }
    if root.get("servers").is_some_and(Value::is_object)
        || root
            .get("mcp")
            .and_then(|m| m.get("servers"))
            .is_some_and(Value::is_object)
    {
        return Some(ExternalAppKind::VsCode);
    }
    if let Some(mcp_servers) = root.get("mcpServers").and_then(Value::as_object) {
        let uses_cursor_http = mcp_servers.values().any(|entry| {
            entry.as_object().is_some_and(|obj| {
                obj.contains_key("url")
                    || obj.contains_key("serverUrl")
                    || obj.contains_key("headers")
                    || obj.contains_key("type")
            })
        });
        return Some(if uses_cursor_http {
            ExternalAppKind::Cursor
        } else {
            ExternalAppKind::ClaudeDesktop
        });
    }
    None
}

/// Unified external config dispatcher that detects the source format from an
/// optional `path_hint` and/or document structure and parses MCP servers and/or
/// model configurations with strict secret separation.
///
/// Never reads files from disk; operates solely on the caller-supplied
/// `config_text`, which is JSON/JSONC, or YAML for Continue.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if the input is malformed, exceeds
/// [`MAX_CONFIG_IMPORT_BYTES`], cannot be recognized as a supported format, or
/// contains invalid entries.
pub fn detect_and_import_external_config(
    path_hint: Option<&str>,
    config_text: &str,
) -> Result<ExternalConfigImport, ProviderError> {
    let detected_by_path = path_hint.and_then(detect_app_from_path_hint);
    let source = match detected_by_path {
        Some(app) => app,
        None => {
            let root = parse_json_or_yaml_root("external config", config_text)?;
            detect_app_from_json(&root).ok_or_else(|| {
                ProviderError::InvalidConfig(
                    "unable to detect external config format (expected Claude Desktop, Cursor, VS Code, Zed, or Continue config)"
                        .to_owned(),
                )
            })?
        }
    };

    match source {
        ExternalAppKind::ClaudeDesktop => {
            let mcp_servers = import_claude_desktop_mcp_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers,
                provider_models: Vec::new(),
                warnings: Vec::new(),
            })
        }
        ExternalAppKind::Cursor => {
            let mcp_servers = import_cursor_mcp_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers,
                provider_models: Vec::new(),
                warnings: Vec::new(),
            })
        }
        ExternalAppKind::VsCode => {
            let mcp_servers = import_vscode_mcp_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers,
                provider_models: Vec::new(),
                warnings: Vec::new(),
            })
        }
        ExternalAppKind::Zed => {
            let zed = import_zed_settings_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers: zed.mcp_servers,
                provider_models: zed.provider_models,
                warnings: zed.warnings,
            })
        }
        ExternalAppKind::Continue => {
            let imported = import_continue_config(config_text)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers: imported.mcp_servers,
                provider_models: imported.provider_models,
                warnings: imported.warnings,
            })
        }
    }
}

/// Returns the compile-time target platform (`MacOs`, `Linux`, or `Windows`).
#[must_use]
pub const fn current_target_platform() -> TargetPlatform {
    if cfg!(target_os = "macos") {
        TargetPlatform::MacOs
    } else if cfg!(target_os = "windows") {
        TargetPlatform::Windows
    } else {
        TargetPlatform::Linux
    }
}

/// Returns platform-standard candidate external config paths for the current OS.
///
/// Strictly metadata-only: **never** opens, stats, or reads any file from disk.
#[must_use]
pub fn default_external_config_paths() -> Vec<ExternalConfigCandidate> {
    let platform = current_target_platform();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    external_config_paths_for_platform(platform, &home)
}

/// Returns deterministic candidate external config paths for any target
/// operating system (`MacOs`, `Linux`, `Windows`) rooted at `home_dir`.
///
/// Strictly metadata-only: performs zero filesystem I/O.
#[must_use]
pub fn external_config_paths_for_platform(
    platform: TargetPlatform,
    home_dir: &Path,
) -> Vec<ExternalConfigCandidate> {
    let claude_path = match platform {
        TargetPlatform::MacOs => home_dir
            .join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude_desktop_config.json"),
        TargetPlatform::Linux => home_dir
            .join(".config")
            .join("Claude")
            .join("claude_desktop_config.json"),
        TargetPlatform::Windows => home_dir
            .join("AppData")
            .join("Roaming")
            .join("Claude")
            .join("claude_desktop_config.json"),
    };

    let cursor_path = home_dir.join(".cursor").join("mcp.json");

    let vscode_path = match platform {
        TargetPlatform::MacOs => home_dir
            .join("Library")
            .join("Application Support")
            .join("Code")
            .join("User")
            .join("mcp.json"),
        TargetPlatform::Linux => home_dir
            .join(".config")
            .join("Code")
            .join("User")
            .join("mcp.json"),
        TargetPlatform::Windows => home_dir
            .join("AppData")
            .join("Roaming")
            .join("Code")
            .join("User")
            .join("mcp.json"),
    };

    let zed_path = match platform {
        TargetPlatform::MacOs | TargetPlatform::Linux => {
            home_dir.join(".config").join("zed").join("settings.json")
        }
        TargetPlatform::Windows => home_dir
            .join("AppData")
            .join("Roaming")
            .join("Zed")
            .join("settings.json"),
    };

    // Continue ignores `config.json` when `config.yaml` exists, so list YAML first.
    let continue_dir = home_dir.join(".continue");
    let continue_yaml_path = continue_dir.join("config.yaml");
    let continue_json_path = continue_dir.join("config.json");

    vec![
        ExternalConfigCandidate {
            app: ExternalAppKind::ClaudeDesktop,
            display_name: "Claude Desktop".to_owned(),
            platform,
            path: claude_path,
            description: "MCP stdio server definitions (`mcpServers`)".to_owned(),
        },
        ExternalConfigCandidate {
            app: ExternalAppKind::Cursor,
            display_name: "Cursor".to_owned(),
            platform,
            path: cursor_path,
            description: "MCP stdio and HTTP/SSE server definitions (`mcpServers`)".to_owned(),
        },
        ExternalConfigCandidate {
            app: ExternalAppKind::VsCode,
            display_name: "VS Code".to_owned(),
            platform,
            path: vscode_path,
            description: "User MCP server definitions (`servers`)".to_owned(),
        },
        ExternalConfigCandidate {
            app: ExternalAppKind::Zed,
            display_name: "Zed".to_owned(),
            platform,
            path: zed_path,
            description: "MCP `context_servers` and OpenAI-compatible `language_models`".to_owned(),
        },
        ExternalConfigCandidate {
            app: ExternalAppKind::Continue,
            display_name: "Continue".to_owned(),
            platform,
            path: continue_yaml_path,
            description: "Provider models (`models`) and MCP servers (`mcpServers`)".to_owned(),
        },
        ExternalConfigCandidate {
            app: ExternalAppKind::Continue,
            display_name: "Continue (deprecated config.json)".to_owned(),
            platform,
            path: continue_json_path,
            description: "Provider models and experimental MCP servers".to_owned(),
        },
    ]
}
