//! Recognizes which app a file belongs to, and where such files are.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use shale_core::events::ExternalAppKind;

use crate::error::ProviderError;

use super::continue_dev::{import_continue_config, legacy_continue_mcp_servers};
use super::editors::{parse_claude_desktop_mcp_json, parse_cursor_mcp_json, parse_vscode_mcp_json};
use super::mcp_entry::parse_json_or_yaml_root;
use super::security::quoted_list;
use super::zed::import_zed_settings_json;
use super::{
    ExternalConfigCandidate, ExternalConfigImport, ImportedMcpServer, ImportedProviderModel,
    TargetPlatform,
};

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
    // Continue ignores `config.json` when `config.yaml` exists, so list YAML first.
    let continue_json = external_config_path_from_env(ExternalAppKind::Continue, platform, &env)
        .map(|yaml_path| ExternalConfigCandidate {
            app: ExternalAppKind::Continue,
            display_name: "Continue (deprecated config.json)".to_owned(),
            platform,
            path: yaml_path.with_file_name("config.json"),
            description: "Provider models and experimental MCP servers".to_owned(),
        });
    [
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
    .chain(continue_json)
    .collect()
}
