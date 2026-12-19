//! Clean-room, read-only external config importers for switching to Shale in seconds.
//!
//! Parses MCP server definitions and model/provider configurations from:
//! - Claude Desktop (`claude_desktop_config.json`)
//! - Cursor (`.cursor/mcp.json`)
//! - VS Code (`.vscode/mcp.json`)
//! - Zed (`settings.json` — `context_servers` and `language_models`)
//! - Continue (`~/.continue/config.json` — `models`)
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

mod detect;
mod security;
mod sources;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use shale_core::ids::ProviderId;
use shale_core::mcp::{McpServerConfig, McpTransport};
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};

use crate::error::REDACTED;
use security::slugify;

pub use detect::{
    current_target_platform, default_external_config_paths, detect_and_import_external_config,
    external_config_paths_for_platform,
};
pub use security::{is_secret_env_key, is_secret_header_name, looks_like_secret_value};
pub use sources::{
    import_claude_desktop_mcp_json, import_continue_config_json, import_cursor_mcp_json,
    import_vscode_mcp_json, import_zed_settings_json,
};

/// Maximum input JSON/JSONC byte length accepted by any config importer (4 MiB).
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
/// (such as Zed `settings.json` or Continue `config.json`).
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
