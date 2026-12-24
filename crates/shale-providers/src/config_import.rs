//! Clean-room, read-only external config importers for switching to Shale in seconds.
//!
//! Parses MCP server definitions and model/provider configurations from:
//! - Claude Desktop (`claude_desktop_config.json`)
//! - Cursor (`.cursor/mcp.json`)
//! - VS Code (`.vscode/mcp.json`)
//! - Zed (`settings.json` — `context_servers` and `language_models`)
//! - Continue (`~/.continue/config.yaml`, `.continue/mcpServers/*.yaml` and the deprecated
//!   `config.json` — `models` and MCP servers)
//!
//! # Security Guarantees
//! - **Read-only & explicit**: [`default_external_config_paths`] and
//!   [`external_config_path_from_env`] only compute candidate file locations
//!   and never touch the filesystem.
//! - **Zero plaintext secret persistence**: Secret-looking environment variables,
//!   HTTP headers, arguments, URL paths, and provider `apiKey` fields are
//!   stripped from non-secret configs and isolated inside [`SecretKey`] wrappers
//!   so callers persist them exclusively in the OS keychain.
//! - **No unresolved placeholders**: environment variables and headers whose value
//!   still contains an IDE `${...}` reference are left unset with a warning.
//! - **One key slot per endpoint**: a provider entry with its own base URL never shares
//!   the keychain account of a built-in provider, so a key saved for one address is never
//!   sent to another.
//! - **Redacted diagnostics**: Every struct's [`fmt::Debug`] implementation and
//!   every returned [`ProviderError`] scrubs credentials.
//! - **SSRF & scheme guards**: Remote HTTP/SSE MCP endpoints and imported
//!   provider base URLs are validated to block link-local/cloud metadata hosts,
//!   embedded URL credentials, and plaintext non-loopback `http://`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
pub use shale_core::events::ExternalAppKind;
use shale_core::ids::ProviderId;
use shale_core::mcp::{McpServerConfig, McpTransport};
use shale_core::mcp_credentials::{mask_args, mask_url_path};
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};
use url::Url;

use crate::error::{ProviderError, REDACTED, redact};
use crate::http::validate_base_url;
use crate::presets::{ProviderPreset, find_provider_preset, find_provider_preset_by_url};
use crate::updater::sha256_hex;
use crate::yaml_config::parse_yaml_mapping;

/// Maximum input JSON/JSONC/YAML byte length accepted by any config importer (4 MiB).
pub const MAX_CONFIG_IMPORT_BYTES: usize = 4 * 1024 * 1024;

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
/// Secret-looking environment variables, HTTP headers, arguments, and URL paths
/// are separated into the `secret_*` fields wrapped in [`SecretKey`] so callers
/// store them exclusively in the OS keychain.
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
    /// Whether the server is enabled. `false` when explicitly disabled in source, or
    /// when Shale cannot run the entry as written (legacy SSE transport, unresolved
    /// placeholders in the launch command); [`Self::warnings`] then says why. Always
    /// `false` for Continue, whose files a cloned repository can bring along.
    pub enabled: bool,
    /// Secret-looking environment variables (`KEY -> SecretKey`) for OS keychain storage ONLY.
    pub secret_env_vars: BTreeMap<String, SecretKey>,
    /// Secret-looking HTTP headers (`Header -> SecretKey`) for OS keychain storage ONLY.
    pub secret_headers: BTreeMap<String, SecretKey>,
    /// Full text of arguments that contain a credential, by position. The
    /// transport holds their masked form.
    pub secret_args: BTreeMap<usize, SecretKey>,
    /// Full endpoint URL when its path contains a credential. The transport
    /// holds its masked form.
    pub secret_url: Option<SecretKey>,
    /// Env vars and headers that the file names but that were left unset, because their value
    /// is `null` or an unresolved placeholder. The user may have set them in Shale since.
    pub unset_names: Vec<String>,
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
            .field("secret_args", &self.secret_args.keys())
            .field("has_secret_url", &self.secret_url.is_some())
            .field("unset_names", &self.unset_names)
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl ImportedMcpServer {
    /// Converts this imported entry into a secret-free [`McpServerConfig`].
    ///
    /// Secret env vars and secret headers are intentionally excluded; store them
    /// in the OS keychain using [`Self::keychain_account_for_env`] and
    /// [`Self::keychain_account_for_header`]. Arguments and URLs that contain a
    /// credential are masked; [`Self::to_mcp_server_config_with_secrets`]
    /// restores all of them.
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

    /// Converts this imported entry into an [`McpServerConfig`] including every
    /// extracted credential.
    ///
    /// Only pass the result to a store that moves credentials to the OS
    /// keychain before persisting anything.
    #[must_use]
    pub fn to_mcp_server_config_with_secrets(&self) -> McpServerConfig {
        let mut config = self.to_mcp_server_config();
        let expose =
            |(name, secret): (&String, &SecretKey)| (name.clone(), secret.expose().to_owned());
        match &mut config.transport {
            McpTransport::Stdio { args, env, .. } => {
                env.extend(self.secret_env_vars.iter().map(expose));
                for (index, secret) in &self.secret_args {
                    if let Some(arg) = args.get_mut(*index) {
                        *arg = secret.expose().to_owned();
                    }
                }
            }
            McpTransport::Http { url, headers } => {
                headers.extend(self.secret_headers.iter().map(expose));
                if let Some(secret) = &self.secret_url {
                    *url = secret.expose().to_owned();
                }
            }
        }
        config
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
    /// OS keychain account for [`Self::api_key`]. It is the account of a built-in provider
    /// only if the entry uses that provider's base URL, otherwise one of its own.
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
    /// Non-fatal top-level warnings, including one per skipped server or provider.
    pub warnings: Vec<String>,
}

/// Combined import result for a Continue configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContinueConfigImport {
    /// MCP servers from `mcpServers` or `experimental.modelContextProtocolServers`.
    pub mcp_servers: Vec<ImportedMcpServer>,
    /// Provider/model entries from the `models` array.
    pub provider_models: Vec<ImportedProviderModel>,
    /// Non-fatal top-level warnings: one per skipped server or model.
    pub warnings: Vec<String>,
}

/// Most models, and most MCP servers, accepted from one Continue file. Every entry costs
/// keychain and database writes and can add a warning, so a hostile file needs a limit.
const MAX_CONTINUE_ENTRIES: usize = 500;

/// Longest model or server name taken from a Continue file, in characters.
const MAX_CONTINUE_NAME_CHARS: usize = 120;

/// Unified import bundle returned by [`detect_and_import_external_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalConfigImport {
    /// Detected external application format.
    pub source: ExternalAppKind,
    /// Imported MCP server definitions (secrets separated).
    pub mcp_servers: Vec<ImportedMcpServer>,
    /// Imported LLM provider/model definitions (API keys isolated).
    pub provider_models: Vec<ImportedProviderModel>,
    /// Non-fatal warnings across the imported config: one per skipped entry, plus every
    /// [`ImportedMcpServer::warnings`] and [`ImportedProviderModel::warnings`] item
    /// prefixed with its server or model name.
    pub warnings: Vec<String>,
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

/// Returns `true` if `value` contains an unresolved IDE variable reference
/// (`${input:id}`, `${env:NAME}`, `${workspaceFolder}`, ...) anywhere in the string,
/// or is a `$env:NAME` reference. Shale does not expand these, so such a value is
/// never usable as a credential or setting.
fn contains_placeholder(value: &str) -> bool {
    braced_references(value).next().is_some() || is_env_reference(value)
}

/// Yields the text between the braces of every `${...}` reference in `value`.
fn braced_references(value: &str) -> impl Iterator<Item = &str> {
    let mut rest = value;
    std::iter::from_fn(move || {
        let (_, after_open) = rest.split_once("${")?;
        let (reference, after_close) = after_open.split_once('}')?;
        rest = after_close;
        Some(reference)
    })
}

/// Returns `true` if the whole of `value` is a `$env:NAME` reference.
fn is_env_reference(value: &str) -> bool {
    value
        .trim()
        .strip_prefix("$env:")
        .is_some_and(|name| !name.is_empty())
}

/// Formats names for a warning as `` `A`, `B` ``.
fn quoted_list(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Prefix of keychain accounts that belong to one imported base URL.
const ENDPOINT_ACCOUNT_PREFIX: &str = "endpoint:";

/// Returns `true` if `account` belongs to a single imported base URL instead of a built-in
/// provider. Such an entry must only use the key saved for it, never one from the
/// environment, because `OPENAI_API_KEY` and similar variables belong to the provider's
/// own address.
#[must_use]
pub fn is_endpoint_keychain_account(account: &str) -> bool {
    account.starts_with(ENDPOINT_ACCOUNT_PREFIX)
}

/// Normalizes a base URL for comparison: host case, default port, trailing slashes, the two
/// spellings of loopback, and the API version that is often left out for a cloud provider.
fn endpoint_identity(base_url: &str) -> String {
    let Ok(mut url) = Url::parse(base_url.trim()) else {
        return base_url.trim().to_owned();
    };
    // Presets are written with `127.0.0.1`, but config files often say `localhost`.
    if url.host_str() == Some("localhost") {
        // A failure keeps the name, which only makes the comparison stricter.
        let _ = url.set_host(Some("127.0.0.1"));
    }
    let origin = url.origin();
    let path = url.path().trim_end_matches('/');
    // `https://api.anthropic.com` and `https://api.anthropic.com/v1` are one endpoint.
    let default_url = ProviderKind::ALL
        .iter()
        .filter(|kind| path.is_empty() && !kind.is_local())
        .filter_map(|kind| Url::parse(kind.default_base_url()).ok())
        .find(|default_url| default_url.origin() == origin);
    let path = default_url.as_ref().map_or(path, |url| url.path());
    format!("{}{path}", origin.ascii_serialization())
}

/// Returns `true` if two base URLs are the same address, so that one key fits both.
#[must_use]
pub fn is_same_endpoint(first: &str, second: &str) -> bool {
    endpoint_identity(first) == endpoint_identity(second)
}

/// Keychain account that belongs to `base_url` alone, for a provider of `kind`.
fn endpoint_keychain_account(kind: ProviderKind, base_url: &str) -> String {
    let kind_slug = kind
        .default_keychain_account()
        .trim_start_matches("provider:");
    format!(
        "{ENDPOINT_ACCOUNT_PREFIX}{kind_slug}:{}",
        sha256_hex(endpoint_identity(base_url).as_bytes())
    )
}

/// Keychain account that only the provider `id` uses. An import takes it when the usual
/// account already holds a key, because that key may belong to another address.
#[must_use]
pub fn own_endpoint_keychain_account(kind: ProviderKind, id: ProviderId) -> String {
    let kind_slug = kind
        .default_keychain_account()
        .trim_start_matches("provider:");
    format!("{ENDPOINT_ACCOUNT_PREFIX}{kind_slug}:{id}")
}

/// Selects the keychain account for an imported provider entry.
///
/// A key belongs to one endpoint. `built_in` is the `(account, base URL)` of the matching
/// built-in provider, and its account is used only when the entry has that same base URL.
/// Any other URL gets an account derived from the URL itself, so that a stored key is never
/// sent to a different address and an imported key never replaces a built-in one.
fn keychain_account_for_endpoint(
    kind: ProviderKind,
    built_in: Option<(&str, &str)>,
    base_url: &str,
) -> String {
    match built_in {
        Some((account, built_in_url)) if is_same_endpoint(built_in_url, base_url) => {
            account.to_owned()
        }
        _ => endpoint_keychain_account(kind, base_url),
    }
}

/// Validates an imported provider base URL. Like an MCP `url`, it cannot be used while it
/// still contains a placeholder.
fn validate_imported_base_url(kind: ProviderKind, raw: &str) -> Result<String, ProviderError> {
    if contains_placeholder(raw) {
        return Err(ProviderError::InvalidConfig(
            "the base URL contains an unresolved placeholder; add this provider in Shale settings with its real URL"
                .to_owned(),
        ));
    }
    Ok(validate_base_url(kind, raw, false)?.url)
}

/// Fails for an entry without a base URL if the address of its preset is only a template, such
/// as `https://your-resource.openai.azure.com/openai/v1`. Its key must not be sent there.
fn require_real_base_url(
    preset: Option<&ProviderPreset>,
    field: &str,
) -> Result<(), ProviderError> {
    match preset {
        Some(preset) if preset.url_is_template => Err(ProviderError::InvalidConfig(format!(
            "{} needs the address of your own account, but the entry has no `{field}`; add this provider in Shale settings with its URL",
            preset.display_name
        ))),
        _ => Ok(()),
    }
}

/// Reads an API key from the first of `fields` that is present. An unresolved placeholder
/// is not a key: it is dropped with a warning, because saving it would replace a working
/// key in the keychain. `kind`, `account` and `base_url` are those the entry is saved with.
fn import_api_key(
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
    if contains_placeholder(trimmed) {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{server_name}`: `url` contains an unresolved IDE placeholder; add this server in Shale settings with its real URL"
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

/// Parses a configuration file that may be JSON, JSONC or YAML.
///
/// The format is chosen from the content, because the caller may not know the file name.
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

const ARG_CREDENTIAL_WARNING: &str = "a command-line argument contains a credential, which other local processes can read while the server runs; use an environment variable if the server supports one";

/// Masks arguments that contain credentials and returns their full text by
/// position.
fn partition_args(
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
fn partition_url(url: String) -> (String, Option<SecretKey>) {
    let masked = mask_url_path(&url);
    if masked == url {
        (url, None)
    } else {
        (masked, Some(SecretKey::new(url)))
    }
}

type PartitionedMap = (BTreeMap<String, String>, BTreeMap<String, SecretKey>);

fn partition_env_map(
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

fn partition_headers_map(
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

fn explicit_transport_type(obj: &Map<String, Value>) -> Option<String> {
    obj.get("type")
        .or_else(|| obj.get("transport"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
}

/// Warns about source fields that change how a server runs but have no Shale equivalent.
fn warn_unsupported_fields(obj: &Map<String, Value>, warnings: &mut Vec<String>) {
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
fn remote_transport_is_supported(transport_type: Option<&str>, warnings: &mut Vec<String>) -> bool {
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
fn launch_command_is_resolved(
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

/// Message of `err` without the "invalid configuration" prefix, for use inside a warning.
fn entry_error_message(err: ProviderError) -> String {
    match err {
        ProviderError::InvalidConfig(message) => message,
        other => other.to_string(),
    }
}

/// Fails an import in which every entry was skipped, so that callers do not report
/// success for a file that contributed nothing.
fn nothing_importable_error(label: &str, skipped: &[String]) -> ProviderError {
    let mut message = format!("{label}: nothing could be imported. ");
    message.push_str(&skipped[..skipped.len().min(MAX_SKIPPED_IN_ERROR)].join("; "));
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
fn parse_server_map(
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
type McpServersWithWarnings = (Vec<ImportedMcpServer>, Vec<String>);

fn import_server_map(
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
/// Entries that cannot be imported are skipped. Use [`detect_and_import_external_config`]
/// to also receive one warning per skipped entry.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `mcpServers` map, or if no server entry could be imported.
pub fn import_claude_desktop_mcp_json(
    json_str: &str,
) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    parse_claude_desktop_mcp_json(json_str).map(|(servers, _)| servers)
}

fn parse_claude_desktop_mcp_json(json_str: &str) -> Result<McpServersWithWarnings, ProviderError> {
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

    import_server_map(
        "Claude Desktop config",
        ExternalAppKind::ClaudeDesktop,
        servers_map,
        false,
    )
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
/// Entries that cannot be imported are skipped. Use [`detect_and_import_external_config`]
/// to also receive one warning per skipped entry.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `mcpServers` object, or if no server entry could be imported.
pub fn import_cursor_mcp_json(json_str: &str) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    parse_cursor_mcp_json(json_str).map(|(servers, _)| servers)
}

fn parse_cursor_mcp_json(json_str: &str) -> Result<McpServersWithWarnings, ProviderError> {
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

    import_server_map(
        "Cursor MCP config",
        ExternalAppKind::Cursor,
        servers_map,
        true,
    )
}

// ---------------------------------------------------------------------------
// 3. VS Code (`.vscode/mcp.json`)
// ---------------------------------------------------------------------------

/// Parses a VS Code `.vscode/mcp.json` document (`servers` map, or nested
/// `mcp.servers` from `settings.json`) supporting stdio and HTTP/SSE servers
/// as well as JSONC comments and trailing commas.
///
/// Entries that cannot be imported are skipped. Use [`detect_and_import_external_config`]
/// to also receive one warning per skipped entry.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `servers` map, or if no server entry could be imported.
pub fn import_vscode_mcp_json(json_str: &str) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    parse_vscode_mcp_json(json_str).map(|(servers, _)| servers)
}

fn parse_vscode_mcp_json(json_str: &str) -> Result<McpServersWithWarnings, ProviderError> {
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

    import_server_map(
        "VS Code MCP config",
        ExternalAppKind::VsCode,
        servers_map,
        true,
    )
}

// ---------------------------------------------------------------------------
// 4. Zed (`settings.json` — `context_servers` + `language_models`)
// ---------------------------------------------------------------------------

/// Parses a Zed `settings.json` (JSONC) document, extracting both MCP
/// `context_servers` (flat or nested `command` object, plus remote `url`)
/// and `language_models` (`openai_compatible`, `ollama`, `openai`, `anthropic`,
/// `google`).
///
/// Servers and providers that cannot be imported are skipped with one warning each in
/// [`ZedSettingsImport::warnings`].
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, or if the file defines
/// servers or providers and none of them could be imported.
pub fn import_zed_settings_json(json_str: &str) -> Result<ZedSettingsImport, ProviderError> {
    let root = parse_config_root("Zed settings", json_str, true)?;
    let mut result = ZedSettingsImport::default();
    let mut skipped = Vec::new();

    if let Some(ctx_val) = root.get("context_servers") {
        let Some(ctx_map) = ctx_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `context_servers` must be a JSON object".to_owned(),
            ));
        };
        result.mcp_servers = parse_server_map(ctx_map, &mut skipped, parse_zed_context_server);
    }

    if let Some(lm_val) = root.get("language_models") {
        let Some(lm_map) = lm_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `language_models` must be a JSON object".to_owned(),
            ));
        };
        parse_zed_language_models(lm_map, &mut result, &mut skipped);
    }

    if result.mcp_servers.is_empty() && result.provider_models.is_empty() && !skipped.is_empty() {
        return Err(nothing_importable_error("Zed settings", &skipped));
    }
    result.warnings.extend(skipped);

    Ok(result)
}

fn parse_zed_context_server(name: &str, entry: &Value) -> Result<ImportedMcpServer, ProviderError> {
    let Some(obj) = entry.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed context server `{name}`: configuration must be a JSON object"
        )));
    };
    // Zed stores extension-installed servers as `{ "enabled": ..., "settings": {...} }`. The
    // launch command lives inside the extension, so there is nothing Shale could run.
    if (obj.contains_key("settings")
        || obj.get("source").and_then(Value::as_str) == Some("extension"))
        && !obj.contains_key("command")
        && !obj.contains_key("url")
    {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed context server `{name}`: extension server, not importable"
        )));
    }
    let enabled = entry_enabled(obj);
    let mut unset_names = Vec::new();
    let mut warnings = Vec::new();

    // Remote HTTP/SSE server
    if let Some(raw_url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (url, secret_url) = partition_url(validate_mcp_url(name, raw_url)?);
        let (headers, secret_headers) =
            partition_headers_map(name, obj.get("headers"), &mut unset_names, &mut warnings)?;
        let (_, secret_env_vars) =
            partition_env_map(name, obj.get("env"), &mut unset_names, &mut warnings)?;
        let protocol_hint = explicit_transport_type(obj);
        let enabled =
            remote_transport_is_supported(protocol_hint.as_deref(), &mut warnings) && enabled;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source: ExternalAppKind::Zed,
            transport: ImportedMcpTransport::Http {
                url,
                headers,
                protocol_hint,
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
        let (env, secret_env_vars) =
            partition_env_map(name, env_source, &mut unset_names, &mut warnings)?;
        warn_unsupported_fields(obj, &mut warnings);
        let enabled = launch_command_is_resolved(path, &args, env_source, &mut warnings) && enabled;
        let (args, secret_args) = partition_args(args, &mut warnings);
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
            secret_args,
            secret_url: None,
            unset_names,
            warnings,
        });
    }

    // Flat Zed shape: { "command": "npx", "args": [...], "env": {...} }
    parse_mcp_entry(ExternalAppKind::Zed, name, entry, true)
}

fn parse_zed_language_models(
    lm_map: &Map<String, Value>,
    result: &mut ZedSettingsImport,
    skipped: &mut Vec<String>,
) {
    let mut import_provider = |label: &str, fallback_kind: ProviderKind, cfg_val: &Value| {
        let parsed = cfg_val
            .as_object()
            .ok_or_else(|| ProviderError::InvalidConfig("must be a JSON object".to_owned()))
            .and_then(|cfg_obj| {
                extract_zed_provider_models(label, fallback_kind, cfg_obj, &mut result.warnings)
            });
        match parsed {
            Ok(models) => result.provider_models.extend(models),
            Err(err) => skipped.push(format!(
                "Skipped Zed language model provider `{label}`: {}",
                entry_error_message(err)
            )),
        }
    };

    if let Some(compat_val) = lm_map.get("openai_compatible") {
        if let Some(compat_map) = compat_val.as_object() {
            for (provider_name, cfg_val) in compat_map {
                import_provider(provider_name, ProviderKind::OpenAiCompatible, cfg_val);
            }
        } else {
            import_provider(
                "openai_compatible",
                ProviderKind::OpenAiCompatible,
                compat_val,
            );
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
            import_provider(key, default_kind, cfg_val);
        }
    }
}

fn extract_zed_provider_models(
    provider_label: &str,
    fallback_kind: ProviderKind,
    cfg_obj: &Map<String, Value>,
    top_warnings: &mut Vec<String>,
) -> Result<Vec<ImportedProviderModel>, ProviderError> {
    let mut out = Vec::new();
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
        validate_imported_base_url(provider_kind, raw_url)?
    } else if let Some(preset) = &matched_preset {
        require_real_base_url(Some(preset), "api_url")?;
        preset.base_url.clone()
    } else {
        let def = provider_kind.default_base_url();
        if def.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "requires a non-empty `api_url`".to_owned(),
            ));
        }
        def.to_owned()
    };

    let built_in = match &matched_preset {
        Some(preset) => (preset.keychain_account.as_str(), preset.base_url.as_str()),
        None => (
            provider_kind.default_keychain_account(),
            provider_kind.default_base_url(),
        ),
    };
    let keychain_account =
        keychain_account_for_endpoint(provider_kind, Some(built_in), &validated_url);

    let mut key_warnings = Vec::new();
    let api_key = import_api_key(
        cfg_obj,
        ["api_key", "apiKey"],
        provider_kind,
        &keychain_account,
        &validated_url,
        &mut key_warnings,
    );
    top_warnings.extend(
        key_warnings
            .into_iter()
            .map(|warning| format!("Zed language model provider `{provider_label}`: {warning}")),
    );

    let preset_id = matched_preset.as_ref().map(|p| p.id.clone());

    let Some(models_val) = cfg_obj.get("available_models") else {
        // Provider configured without explicit model list: emit one placeholder entry.
        let default_model = matched_preset
            .as_ref()
            .and_then(|p| p.default_models.first().map(|m| m.id.clone()))
            .unwrap_or_default();
        out.push(ImportedProviderModel {
            title: provider_label.to_owned(),
            source: ExternalAppKind::Zed,
            preset_id,
            provider_kind,
            base_url: Some(validated_url),
            model_id: default_model,
            keychain_account,
            api_key,
            warnings: Vec::new(),
        });
        return Ok(out);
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
            base_url: Some(validated_url.clone()),
            model_id: model_id.to_owned(),
            keychain_account: keychain_account.clone(),
            api_key: api_key.clone(),
            warnings: Vec::new(),
        });
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// 5. Continue (`~/.continue/config.yaml` and the deprecated `config.json`)
// ---------------------------------------------------------------------------

/// Parses a Continue configuration file, in the current YAML format or the
/// deprecated `config.json` format, importing both models and MCP servers.
///
/// MCP servers are read from `mcpServers` and from the legacy
/// `experimental.modelContextProtocolServers` array.
///
/// Continue template references such as `${{ secrets.NAME }}` are unresolved placeholders
/// like any other `${...}`: a key, env var or header that holds one is left unset with a
/// warning.
///
/// Models and servers that cannot be imported are skipped with one warning each in
/// [`ContinueConfigImport::warnings`]. Imported servers are never enabled: the user turns
/// them on after checking what they run.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed input, when the file holds
/// nothing that can be imported, or when it lists more than 500 models or MCP servers.
pub fn import_continue_config(config_text: &str) -> Result<ContinueConfigImport, ProviderError> {
    let root = parse_json_or_yaml_root("Continue config", config_text)?;
    let mut result = ContinueConfigImport::default();
    let mut skipped = Vec::new();

    let entry_count = |entries: Option<&Value>| match entries {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Object(map)) => map.len(),
        _ => 0,
    };
    let server_count =
        entry_count(root.get("mcpServers")) + entry_count(legacy_continue_mcp_servers(&root));
    if entry_count(root.get("models")).max(server_count) > MAX_CONTINUE_ENTRIES {
        return Err(ProviderError::InvalidConfig(format!(
            "Continue config: more than {MAX_CONTINUE_ENTRIES} models or MCP servers in one file"
        )));
    }

    // An empty YAML key (`models:`) parses as null and means "not set".
    if let Some(models) = root.get("models").filter(|v| !v.is_null()) {
        if let Some(models) = models.as_array() {
            result.provider_models = parse_continue_models(models, &mut skipped);
        } else {
            skipped.push("`models` must be an array".to_owned());
        }
    }
    if let Some(servers) = root.get("mcpServers").filter(|v| !v.is_null()) {
        parse_continue_mcp_servers("mcpServers", servers, &mut result.mcp_servers, &mut skipped);
    }
    if let Some(servers) = legacy_continue_mcp_servers(&root) {
        parse_continue_mcp_servers(
            "experimental.modelContextProtocolServers",
            servers,
            &mut result.mcp_servers,
            &mut skipped,
        );
    }
    make_mcp_ids_unique(&mut result.mcp_servers);

    if result.provider_models.is_empty() && result.mcp_servers.is_empty() {
        if skipped.is_empty() {
            skipped.push("The file has no `models` or `mcpServers` entries".to_owned());
        }
        return Err(nothing_importable_error("Continue config", &skipped));
    }
    result.warnings = skipped;
    Ok(result)
}

/// Parses only the `models` array of a deprecated Continue `config.json`, mapping
/// recognized providers to built-in presets and isolating every `apiKey` inside a
/// [`SecretKey`]. An `apiKey` that is an unresolved placeholder is left out, with a warning
/// on the model. Use [`import_continue_config`] to import MCP servers as well.
///
/// Models that cannot be imported are skipped. Use [`detect_and_import_external_config`]
/// to also receive one warning per skipped model.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing `models`
/// array, or if no model could be imported.
pub fn import_continue_config_json(
    json_str: &str,
) -> Result<Vec<ImportedProviderModel>, ProviderError> {
    let root = parse_config_root("Continue config", json_str, true)?;
    let Some(models_val) = root.get("models") else {
        return Err(ProviderError::InvalidConfig(
            "Continue config: missing `models` array".to_owned(),
        ));
    };
    let Some(models_arr) = models_val.as_array() else {
        return Err(ProviderError::InvalidConfig(
            "Continue config: `models` must be a JSON array".to_owned(),
        ));
    };
    let mut skipped = Vec::new();
    let models = parse_continue_models(models_arr, &mut skipped);
    if models.is_empty() && !skipped.is_empty() {
        return Err(nothing_importable_error("Continue config", &skipped));
    }
    Ok(models)
}

fn legacy_continue_mcp_servers(root: &Map<String, Value>) -> Option<&Value> {
    root.get("experimental")
        .and_then(|experimental| experimental.get("modelContextProtocolServers"))
        .filter(|servers| !servers.is_null())
}

/// Parses every server independently and adds one message to `skipped` per server that
/// cannot be imported.
fn parse_continue_mcp_servers(
    field: &str,
    servers: &Value,
    imported: &mut Vec<ImportedMcpServer>,
    skipped: &mut Vec<String>,
) {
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
            skipped.push(format!("`{field}` must be an array"));
            return;
        }
    };

    for (idx, (name, entry)) in entries.into_iter().enumerate() {
        if entry.get("uses").is_some() {
            skipped.push(format!("Skipped `{field}[{idx}]`: {HUB_BLOCK_REASON}"));
            continue;
        }
        // Legacy entries have no name.
        let name = name
            .and_then(continue_display_name)
            .unwrap_or_else(|| format!("Continue MCP {}", idx + 1));
        match parse_continue_mcp_entry(&name, entry) {
            Ok(server) => imported.push(server),
            Err(err) => skipped.push(format!("Skipped {}", entry_error_message(err))),
        }
    }
}

/// Makes a name from the file fit for storing and showing. Returns `None` if nothing usable
/// is left, or if the name is an unresolved placeholder.
fn continue_display_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || contains_placeholder(raw) {
        return None;
    }
    let name = raw
        .chars()
        .take(MAX_CONTINUE_NAME_CHARS)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    Some(name)
}

/// Returns `true` if `value` contains a Continue template such as `${{ secrets.NAME }}`.
fn has_continue_template(value: &str) -> bool {
    value.contains("${{")
}

/// Array entries may repeat a name, and servers are stored by ID, so a repeated ID would
/// look like an attempt to replace the earlier server.
fn make_mcp_ids_unique(servers: &mut [ImportedMcpServer]) {
    let mut taken = HashSet::new();
    // Remembering the next suffix for each ID keeps this linear.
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
    if fields.contains_key("url") {
        merge_continue_http_auth(&mut fields);
    }
    // Only Continue expands its templates, so unlike `${NAME}` no shell could make sense of
    // one, and arguments are no place for a secret.
    let command_line = fields.get("command").into_iter().chain(
        fields
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten(),
    );
    if command_line
        .filter_map(Value::as_str)
        .any(has_continue_template)
    {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{name}`: `command` or `args` contain a Continue template, which Shale cannot resolve; add this server in Shale settings, with secrets only in env vars"
        )));
    }
    let mut server = parse_mcp_entry(
        ExternalAppKind::Continue,
        name,
        &Value::Object(fields),
        true,
    )?;
    // An enabled server starts at the next launch, and `.continue/mcpServers/` files are
    // part of cloned repositories. The user decides whether to run one.
    server.enabled = false;
    Ok(server)
}

/// Folds Continue's `requestOptions.headers` and `apiKey` into `headers`, with
/// `apiKey` sent as a bearer token and taking precedence, as Continue does.
///
/// Placeholders are copied as they are: [`partition_headers_map`] leaves them unset.
fn merge_continue_http_auth(fields: &mut Map<String, Value>) {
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
        headers.retain(|header, _| !header.trim().eq_ignore_ascii_case("authorization"));
        headers.insert(
            "Authorization".to_owned(),
            Value::String(format!("Bearer {key}")),
        );
    }
}

/// Why a `uses: owner/block` entry is skipped.
const HUB_BLOCK_REASON: &str = "it refers to a Continue Hub block, which Shale cannot resolve";

/// Parses every model independently and adds one message to `skipped` per model that
/// cannot be imported.
fn parse_continue_models(
    models: &[Value],
    skipped: &mut Vec<String>,
) -> Vec<ImportedProviderModel> {
    let mut imported = Vec::with_capacity(models.len());
    for (idx, item) in models.iter().enumerate() {
        match parse_continue_model(item) {
            Ok(model) => imported.push(model),
            Err(err) => skipped.push(format!(
                "Skipped Continue model `models[{idx}]`: {}",
                entry_error_message(err)
            )),
        }
    }
    imported
}

fn parse_continue_model(item: &Value) -> Result<ImportedProviderModel, ProviderError> {
    let Some(obj) = item.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "must be a JSON object".to_owned(),
        ));
    };
    if obj.contains_key("uses") {
        return Err(ProviderError::InvalidConfig(HUB_BLOCK_REASON.to_owned()));
    }
    let non_empty_string = |field: &str| {
        obj.get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let required_string = |field: &str| {
        let problem = match non_empty_string(field) {
            None => format!("requires a non-empty `{field}` string"),
            Some(value) if contains_placeholder(value) => {
                format!("`{field}` is an unresolved placeholder")
            }
            Some(value) if value.chars().count() > MAX_CONTINUE_NAME_CHARS => {
                format!("`{field}` is too long")
            }
            Some(value) => return Ok(value),
        };
        Err(ProviderError::InvalidConfig(problem))
    };
    // `config.yaml` also lists embedding, reranking and autocomplete models. Without `roles`,
    // Continue uses a model for chat.
    let is_chat_model = obj
        .get("roles")
        .and_then(Value::as_array)
        .is_none_or(|roles| roles.iter().any(|role| role == "chat"));
    if !is_chat_model {
        return Err(ProviderError::InvalidConfig(
            "its `roles` do not include `chat`, the only role that Shale uses".to_owned(),
        ));
    }
    let provider_raw = required_string("provider")?;
    let model_id = required_string("model")?;
    // `config.yaml` calls the label `name`; `config.json` calls it `title`.
    let title = non_empty_string("title")
        .or_else(|| non_empty_string("name"))
        .and_then(continue_display_name)
        .unwrap_or_else(|| format!("{provider_raw} / {model_id}"));
    let api_base = ["apiBase", "api_base"]
        .into_iter()
        .filter_map(|field| obj.get(field))
        .find(|value| !value.is_null());
    let api_base_raw = match api_base {
        None => None,
        Some(Value::String(url)) => Some(url.trim()).filter(|url| !url.is_empty()),
        // Treating it as absent would send the key and the chats to the public address.
        Some(_) => {
            return Err(ProviderError::InvalidConfig(
                "`apiBase` must be a string".to_owned(),
            ));
        }
    };

    let mut warnings = Vec::new();
    let (provider_kind, preset_id, built_in) =
        resolve_continue_provider(provider_raw, api_base_raw, &mut warnings);

    let base_url = match (api_base_raw, &built_in) {
        (Some(custom_url), _) => validate_imported_base_url(provider_kind, custom_url)?,
        (None, Some((_, default_url))) => {
            let preset = preset_id.as_deref().and_then(find_provider_preset);
            require_real_base_url(preset.as_ref(), "apiBase")?;
            default_url.clone()
        }
        (None, None) => {
            return Err(ProviderError::InvalidConfig(format!(
                "unrecognized provider `{provider_raw}` has no `apiBase`; add this provider in Shale settings with its URL"
            )));
        }
    };
    let keychain_account = keychain_account_for_endpoint(
        provider_kind,
        built_in
            .as_ref()
            .map(|(account, url)| (account.as_str(), url.as_str())),
        &base_url,
    );
    let api_key = import_api_key(
        obj,
        ["apiKey", "api_key"],
        provider_kind,
        &keychain_account,
        &base_url,
        &mut warnings,
    );

    Ok(ImportedProviderModel {
        title,
        source: ExternalAppKind::Continue,
        preset_id,
        provider_kind,
        base_url: Some(base_url),
        model_id: model_id.to_owned(),
        keychain_account,
        api_key,
        warnings,
    })
}

/// Maps a Continue provider name to a kind, a preset ID, and the keychain account and base
/// URL of the matching built-in provider (`None` for an unrecognized provider).
fn resolve_continue_provider(
    provider_raw: &str,
    api_base: Option<&str>,
    warnings: &mut Vec<String>,
) -> (ProviderKind, Option<String>, Option<(String, String)>) {
    let norm = provider_raw.trim().to_ascii_lowercase();

    // If a custom `apiBase` matches a curated preset (e.g. provider="openai" + apiBase="https://api.deepseek.com/v1"),
    // prefer that preset so pricing, docs, and keychain slots line up.
    if let Some(preset) = api_base.and_then(find_provider_preset_by_url) {
        return (
            preset.kind,
            Some(preset.id),
            Some((preset.keychain_account, preset.base_url)),
        );
    }

    // Native Shale providers first.
    let native_kind = match norm.as_str() {
        "openai" => Some(ProviderKind::OpenAi),
        "anthropic" => Some(ProviderKind::Anthropic),
        "gemini" | "google" | "google-studio" => Some(ProviderKind::Google),
        "openrouter" | "open-router" => Some(ProviderKind::OpenRouter),
        _ => None,
    };
    if let Some(kind) = native_kind {
        let built_in = (
            kind.default_keychain_account().to_owned(),
            kind.default_base_url().to_owned(),
        );
        return (kind, None, Some(built_in));
    }

    // Check Shale's expanded preset registry (Groq, DeepSeek, Ollama, LM Studio, vLLM, Azure, etc.).
    if let Some(preset) = find_provider_preset(&norm) {
        return (
            preset.kind,
            Some(preset.id),
            Some((preset.keychain_account, preset.base_url)),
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
            Some((preset.keychain_account, preset.base_url)),
        );
    }

    warnings.push(format!(
        "unrecognized Continue provider `{provider_raw}`; imported as OpenAI-compatible"
    ));
    (ProviderKind::OpenAiCompatible, None, None)
}

// ---------------------------------------------------------------------------
// 6. Unified Dispatcher & Platform-Standard Candidate Paths
// ---------------------------------------------------------------------------

fn detect_app_from_path_hint(path_hint: &str) -> Option<ExternalAppKind> {
    let norm = path_hint.trim().replace('\\', "/").to_ascii_lowercase();
    // First, because a project folder above `.continue/` may be named after another app.
    if norm.contains(".continue/")
        || norm.contains("/continue/config.json")
        || norm.contains("/continue/config.yaml")
    {
        return Some(ExternalAppKind::Continue);
    }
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

/// Appends every per-server warning, prefixed with its server name, to the config-level
/// warnings so callers can show one complete list.
fn collect_import_warnings(
    mut config_warnings: Vec<String>,
    servers: &[ImportedMcpServer],
) -> Vec<String> {
    for server in servers {
        for warning in &server.warnings {
            config_warnings.push(format!("MCP server `{}`: {warning}", server.name));
        }
    }
    config_warnings
}

/// Appends model warnings to `config_warnings`, once per distinct text with every model it
/// applies to, because models of one provider usually share the same problem.
fn collect_model_warnings(
    mut config_warnings: Vec<String>,
    models: &[ImportedProviderModel],
) -> Vec<String> {
    let mut titles_by_warning: Vec<(&str, Vec<&str>)> = Vec::new();
    for model in models {
        for warning in &model.warnings {
            match titles_by_warning
                .iter_mut()
                .find(|(text, _)| *text == warning.as_str())
            {
                Some((_, titles)) => titles.push(model.title.as_str()),
                None => titles_by_warning.push((warning, vec![model.title.as_str()])),
            }
        }
    }
    config_warnings.extend(
        titles_by_warning
            .into_iter()
            .map(|(warning, titles)| format!("Model {}: {warning}", quoted_list(&titles))),
    );
    config_warnings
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
/// has entries none of which can be imported.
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
            let (mcp_servers, skipped) = parse_claude_desktop_mcp_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                warnings: collect_import_warnings(skipped, &mcp_servers),
                mcp_servers,
                provider_models: Vec::new(),
            })
        }
        ExternalAppKind::Cursor => {
            let (mcp_servers, skipped) = parse_cursor_mcp_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                warnings: collect_import_warnings(skipped, &mcp_servers),
                mcp_servers,
                provider_models: Vec::new(),
            })
        }
        ExternalAppKind::VsCode => {
            let (mcp_servers, skipped) = parse_vscode_mcp_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                warnings: collect_import_warnings(skipped, &mcp_servers),
                mcp_servers,
                provider_models: Vec::new(),
            })
        }
        ExternalAppKind::Zed => {
            let zed = import_zed_settings_json(config_text)?;
            Ok(ExternalConfigImport {
                source,
                warnings: collect_import_warnings(zed.warnings, &zed.mcp_servers),
                mcp_servers: zed.mcp_servers,
                provider_models: zed.provider_models,
            })
        }
        ExternalAppKind::Continue => {
            let imported = import_continue_config(config_text)?;
            let warnings = collect_import_warnings(imported.warnings, &imported.mcp_servers);
            Ok(ExternalConfigImport {
                source,
                warnings: collect_model_warnings(warnings, &imported.provider_models),
                mcp_servers: imported.mcp_servers,
                provider_models: imported.provider_models,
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

/// Resolves the default config file of `app` on `platform` from environment variables.
///
/// Taking the environment as a lookup function keeps this independent of process-wide
/// state, so every platform's rules can be exercised on any host. Empty variables count
/// as unset. Returns `None` when no variable identifies the required directory.
///
/// - **Linux**: `$XDG_CONFIG_HOME` when it is absolute, otherwise `$HOME/.config`.
/// - **macOS**: `$HOME/Library/Application Support`, except Zed, which uses `$HOME/.config`.
/// - **Windows**: `%APPDATA%`, otherwise `AppData\Roaming` in the user profile.
///
/// Cursor and Continue keep their config in a dot directory in the home directory on
/// every platform.
///
/// Strictly metadata-only: performs zero filesystem I/O.
#[must_use]
pub fn external_config_path_from_env(
    app: ExternalAppKind,
    platform: TargetPlatform,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let dir_var = |name: &str| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = || match platform {
        // Git for Windows and MSYS2 shells export a `HOME` that can differ from the profile
        // directory native apps use, so `USERPROFILE` is authoritative on Windows.
        TargetPlatform::Windows => dir_var("USERPROFILE").or_else(|| dir_var("HOME")),
        TargetPlatform::MacOs | TargetPlatform::Linux => dir_var("HOME"),
    };
    let app_config_dir = || match platform {
        TargetPlatform::MacOs => Some(home()?.join("Library").join("Application Support")),
        // The XDG Base Directory spec requires relative values to be ignored. `has_root`
        // equals `is_absolute` on Unix, and also accepts `/dir` when tests run on Windows.
        TargetPlatform::Linux => dir_var("XDG_CONFIG_HOME")
            .filter(|dir| dir.has_root())
            .or_else(|| Some(home()?.join(".config"))),
        TargetPlatform::Windows => {
            dir_var("APPDATA").or_else(|| Some(home()?.join("AppData").join("Roaming")))
        }
    };

    let path = match app {
        ExternalAppKind::ClaudeDesktop => app_config_dir()?
            .join("Claude")
            .join("claude_desktop_config.json"),
        ExternalAppKind::Cursor => home()?.join(".cursor").join("mcp.json"),
        ExternalAppKind::VsCode => app_config_dir()?.join("Code").join("User").join("mcp.json"),
        ExternalAppKind::Zed => match platform {
            TargetPlatform::MacOs => home()?.join(".config").join("zed"),
            TargetPlatform::Linux => app_config_dir()?.join("zed"),
            TargetPlatform::Windows => app_config_dir()?.join("Zed"),
        }
        .join("settings.json"),
        ExternalAppKind::Continue => home()?.join(".continue").join("config.yaml"),
    };
    Some(path)
}

/// Returns platform-standard candidate external config paths for the current OS.
///
/// Apps whose location cannot be determined from the environment are omitted.
///
/// Strictly metadata-only: **never** opens, stats, or reads any file from disk.
#[must_use]
pub fn default_external_config_paths() -> Vec<ExternalConfigCandidate> {
    external_config_candidates(current_target_platform(), |name| std::env::var_os(name))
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
    external_config_candidates(platform, |name| {
        matches!(name, "HOME" | "USERPROFILE").then(|| home_dir.as_os_str().to_owned())
    })
}

fn external_config_candidates(
    platform: TargetPlatform,
    env: impl Fn(&str) -> Option<OsString>,
) -> Vec<ExternalConfigCandidate> {
    let mut candidates: Vec<ExternalConfigCandidate> = [
        (
            ExternalAppKind::ClaudeDesktop,
            "MCP stdio server definitions (`mcpServers`)",
        ),
        (
            ExternalAppKind::Cursor,
            "MCP stdio and HTTP/SSE server definitions (`mcpServers`)",
        ),
        (
            ExternalAppKind::VsCode,
            "User MCP server definitions (`servers`)",
        ),
        (
            ExternalAppKind::Zed,
            "MCP `context_servers` and OpenAI-compatible `language_models`",
        ),
        (
            ExternalAppKind::Continue,
            "Provider models (`models`) and MCP servers (`mcpServers`)",
        ),
    ]
    .into_iter()
    .filter_map(|(app, description)| {
        Some(ExternalConfigCandidate {
            app,
            display_name: app.display_name().to_owned(),
            platform,
            path: external_config_path_from_env(app, platform, &env)?,
            description: description.to_owned(),
        })
    })
    .collect();
    // Continue ignores `config.json` when `config.yaml` exists, so YAML comes first.
    if let Some(yaml) = candidates
        .iter()
        .find(|candidate| candidate.app == ExternalAppKind::Continue)
    {
        candidates.push(ExternalConfigCandidate {
            app: ExternalAppKind::Continue,
            display_name: "Continue (deprecated config.json)".to_owned(),
            platform,
            path: yaml.path.with_file_name("config.json"),
            description: "Provider models and experimental MCP servers".to_owned(),
        });
    }
    candidates
}
