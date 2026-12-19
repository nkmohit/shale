//! Auto-detection and platform default config path discovery for external apps.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::error::ProviderError;

use super::security::parse_config_root;
use super::sources::{
    import_claude_desktop_mcp_json, import_continue_config_json, import_cursor_mcp_json,
    import_vscode_mcp_json, import_zed_settings_json,
};
use super::{ExternalAppKind, ExternalConfigCandidate, ExternalConfigImport, TargetPlatform};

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
    if norm.contains(".continue/") || norm.contains("/continue/config.json") {
        return Some(ExternalAppKind::Continue);
    }
    None
}

fn detect_app_from_json(root: &Map<String, Value>) -> Option<ExternalAppKind> {
    if root.contains_key("context_servers") || root.contains_key("language_models") {
        return Some(ExternalAppKind::Zed);
    }
    if root.get("models").is_some_and(Value::is_array) {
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
/// optional `path_hint` and/or JSON structure and parses MCP servers and/or
/// model configurations with strict secret separation.
///
/// Never reads files from disk; operates solely on the caller-supplied `json_str`.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if the JSON is malformed, exceeds
/// [`MAX_CONFIG_IMPORT_BYTES`], cannot be recognized as a supported format, or
/// contains invalid entries.
pub fn detect_and_import_external_config(
    path_hint: Option<&str>,
    json_str: &str,
) -> Result<ExternalConfigImport, ProviderError> {
    let detected_by_path = path_hint.and_then(detect_app_from_path_hint);
    let source = match detected_by_path {
        Some(app) => app,
        None => {
            let root = parse_config_root("external config", json_str, true)?;
            detect_app_from_json(&root).ok_or_else(|| {
                ProviderError::InvalidConfig(
                    "unable to detect external config format (expected Claude Desktop, Cursor, VS Code, Zed, or Continue JSON)"
                        .to_owned(),
                )
            })?
        }
    };

    match source {
        ExternalAppKind::ClaudeDesktop => {
            let mcp_servers = import_claude_desktop_mcp_json(json_str)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers,
                provider_models: Vec::new(),
                warnings: Vec::new(),
            })
        }
        ExternalAppKind::Cursor => {
            let mcp_servers = import_cursor_mcp_json(json_str)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers,
                provider_models: Vec::new(),
                warnings: Vec::new(),
            })
        }
        ExternalAppKind::VsCode => {
            let mcp_servers = import_vscode_mcp_json(json_str)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers,
                provider_models: Vec::new(),
                warnings: Vec::new(),
            })
        }
        ExternalAppKind::Zed => {
            let zed = import_zed_settings_json(json_str)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers: zed.mcp_servers,
                provider_models: zed.provider_models,
                warnings: zed.warnings,
            })
        }
        ExternalAppKind::Continue => {
            let provider_models = import_continue_config_json(json_str)?;
            Ok(ExternalConfigImport {
                source,
                mcp_servers: Vec::new(),
                provider_models,
                warnings: Vec::new(),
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

    let continue_path = home_dir.join(".continue").join("config.json");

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
            path: continue_path,
            description: "Provider and model configurations (`models`)".to_owned(),
        },
    ]
}
