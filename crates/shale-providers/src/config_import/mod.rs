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

mod continue_dev;
mod detect;
mod editors;
mod endpoints;
mod mcp_entry;
mod security;
mod zed;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
pub use shale_core::events::ExternalAppKind;
use shale_core::ids::ProviderId;
use shale_core::mcp::{McpServerConfig, McpTransport};
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};

use crate::error::REDACTED;

pub use continue_dev::{import_continue_config, import_continue_config_json};
pub use detect::{
    current_target_platform, default_external_config_paths, detect_and_import_external_config,
    external_config_path_from_env, external_config_paths_for_platform,
};
pub use editors::{
    import_claude_desktop_mcp_json, import_cursor_mcp_json, import_vscode_mcp_json,
    parse_mcp_server_json,
};
pub use endpoints::{
    is_endpoint_keychain_account, is_same_endpoint, own_endpoint_keychain_account,
};
use mcp_entry::slugify;
pub use security::{is_secret_env_key, is_secret_header_name, looks_like_secret_value};
pub use zed::import_zed_settings_json;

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
